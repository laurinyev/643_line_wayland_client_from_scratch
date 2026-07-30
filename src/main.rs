#![allow(unused)]
use std::{ 
    io::{Read, Write, IoSlice}, os::{fd::{AsRawFd, OwnedFd}, unix::net::UnixStream}, borrow::Borrow, mem::MaybeUninit
};

use rustix::{
    fs::*,
    fd::AsFd,
    net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags}
};
use memmap2::MmapMut;

fn u16le(buf: &mut Vec<u8>, x: u16) {
    buf.extend_from_slice(&x.to_ne_bytes());
}

fn u32le(buf: &mut Vec<u8>, x: u32) {
    buf.extend_from_slice(&x.to_ne_bytes());
}

fn string(buf: &mut Vec<u8>, s: &str) {
    let len = s.len() + 1; 

    u32le(buf, len as u32);

    buf.extend_from_slice(s.as_bytes());
    buf.push(0);

    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

struct WaylandIdAllocator{
    latest_id: u32
}

impl WaylandIdAllocator {
    fn new() -> Self {
        Self { latest_id: 1 }
    }

    fn alloc(&mut self) -> u32 {
        self.latest_id += 1;
        return self.latest_id;
    }
}

#[derive(Debug)]
struct WaylandMessage {
    object: u32,
    opcode: u16,
    payload: Vec<u8>,
    fd: Option<OwnedFd>
}

impl WaylandMessage {
    fn new(object: u32, opcode: u16, payload: &[u8], fd: Option<OwnedFd>) -> Self {
        Self { object, opcode, payload: payload.to_vec(), fd }
    }

    fn recv(stream: &mut UnixStream) -> std::io::Result<Self> {
        let mut header = [0u8; 8];
        stream.read_exact(&mut header)?;

        let object = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let opcode = u16::from_le_bytes(header[4..6].try_into().unwrap());
        let size = u16::from_le_bytes(header[6..8].try_into().unwrap());

        let mut payload = vec![0u8; size as usize - 8];
        stream.read_exact(&mut payload)?;
    
        Ok(Self { object, opcode, payload, fd: None })
    }
    
    fn send(&self, stream: &mut UnixStream) -> std::io::Result<()> {
        let mut msg = Vec::new();
        u32le(&mut msg, self.object);
        u16le(&mut msg, self.opcode);
        u16le(&mut msg, (self.payload.len() + 0x8) as u16);
        msg.extend(&self.payload);

        match &self.fd {
            None => {
                stream.write_all(&msg)?;
                stream.flush()?;
            }
            Some(fd) => {
                let iov = [IoSlice::new(&msg)];
                let fds = [fd.as_fd()];

                let mut cmsg_space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(1))];
                let mut cmsg_buffer = SendAncillaryBuffer::new(&mut cmsg_space);
                cmsg_buffer.push(SendAncillaryMessage::ScmRights(&fds));

                sendmsg(&*stream, &iov, &mut cmsg_buffer, SendFlags::empty())
                    .map_err(std::io::Error::from)?;
            }
        }

        Ok(())
    }
   
    fn handle(&self) -> std::io::Result<()> {
        if self.object == 1 {
            match self.opcode {
                0 => {
                    if self.payload.len() < 12{
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            format!("Malformed Wayland protocol error on object {}", self.object)
                        ));
                    }

                    let object_id = u32::from_le_bytes(self.payload[0..4].try_into().unwrap());
                    let code = u32::from_le_bytes(self.payload[4..8].try_into().unwrap());
                    let msg_len = u32::from_le_bytes(self.payload[8..12].try_into().unwrap()) as usize;
                    let message = std::str::from_utf8(&self.payload[12..12 + msg_len - 1])
                        .unwrap_or("<invalid utf8>")
                        .to_string();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        format!("Wayland protocol error on object {} (code {code}): {message}", self.object)
                    ));
                }
                _ => ()
            }
        } 
        Ok(())
    }

    fn check_messages(stream: &mut UnixStream) -> std::io::Result<Option<WaylandMessage>> {
        stream.set_nonblocking(true)?;

        let msg = match Self::recv(stream) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                stream.set_nonblocking(false)?;
                return Ok(None)
            },
            Err(e) => {
                stream.set_nonblocking(false)?;
                return Err(e);
            } 
        };

        match msg.handle() {
            Err(e) => {
                stream.set_nonblocking(false)?;
                return Err(e);
            },
            _ => ()
        };
        stream.set_nonblocking(false)?;
        Ok(Some(msg))
    }
}

#[derive(Debug, Clone)]
struct WaylandGlobal {
    num_name: u32,
    str_name: String,
    version: u32
}

impl WaylandGlobal {
    fn recv(stream: &mut UnixStream) -> std::io::Result<Self> {
        let response = WaylandMessage::recv(stream)?;

        assert_eq!(response.opcode, 0);

        let num_name = u32::from_ne_bytes(response.payload[0..4].try_into().unwrap());
        let str_name_size = u32::from_ne_bytes(response.payload[4..8].try_into().unwrap());

        // minust the null terminator
        let str_name = std::str::from_utf8(&response.payload[8..(str_name_size+7) as usize]) 
                                .or(Err(std::io::Error::new(std::io::ErrorKind::Other, "could not create string")))?;
        let padded = (str_name_size + 3) & !3;
        let version = u32::from_ne_bytes(response.payload[(padded+8) as usize..(padded+12) as usize].try_into().unwrap());
        Ok(
            Self { num_name, str_name: str_name.to_string(), version}
        )
    }

}

#[derive(Debug)]
struct WaylandRegistry {
    id: u32,
    globals: Vec<WaylandGlobal> 
}

impl WaylandRegistry {
    fn get(stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator) -> std::io::Result<Self> {
        let mut msg = Vec::new();
        let new_id = id_alloc.alloc();
        u32le(&mut msg, new_id);
        WaylandMessage::new(1, 1, &msg,None).send(stream)?;

        //recieve the first blocking to wait for the server 
        let first = WaylandGlobal::recv(stream)?; 
        let mut globals = vec![first];

        stream.set_nonblocking(true)?;
        
        'l: loop {
            match WaylandGlobal::recv(stream) {
                Ok(v) => {
                    globals.push(v);   
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break 'l,
                Err(e) => return Err(e)
            }
        };

        stream.set_nonblocking(false)?;
        
        Ok(
            Self { globals, id: new_id }
        )
    }

    fn search(&self, query: &str) -> Option<WaylandGlobal> {
        for g in &self.globals {
            if g.str_name == query {
                return Some(g.clone());
            }
        }

        None
    }

    fn bind(&self, stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, global: WaylandGlobal) -> std::io::Result<u32> {
        let new_id = id_alloc.alloc();
        let mut msg = Vec::new();
       
        u32le(&mut msg, global.num_name);
        string(&mut msg, &global.str_name);
        u32le(&mut msg, global.version);
        u32le(&mut msg, new_id);

        WaylandMessage::new(self.id, 0, &msg,None).send(stream)?;
        Ok(new_id)
    }
}

struct WaylandSurface {
    id: u32
}

impl WaylandSurface {
    fn destroy (&self, stream: &mut UnixStream) -> std::io::Result<()>{
        let mut msg = vec![];
        WaylandMessage::new(self.id, 0, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(())
    }
    fn attach_buffer(&self, stream: &mut UnixStream, buffer: &WaylandBuffer, x: u32, y: u32) -> std::io::Result<()>{
        let mut msg = vec![];
    
        u32le(&mut msg, buffer.id);
        u32le(&mut msg, x);
        u32le(&mut msg, y);

        WaylandMessage::new(self.id, 1, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(())
    }
    fn damage(&self, stream: &mut UnixStream, x: u32, y: u32, width: u32, height: u32) -> std::io::Result<()>{
        let mut msg = vec![];
    
        u32le(&mut msg, x);
        u32le(&mut msg, y);
        u32le(&mut msg, width);
        u32le(&mut msg, height);

        WaylandMessage::new(self.id, 2, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(())
    }
    fn commit(&self, stream: &mut UnixStream) -> std::io::Result<()>{
        let mut msg = vec![];
        WaylandMessage::new(self.id, 6, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(())
    }
    
    
}

struct WaylandCompositor {
    id: u32
}

impl WaylandCompositor {
    fn new(stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, registry: &WaylandRegistry) -> std::io::Result<Self> {
        let id = registry.bind(stream, id_alloc, registry.search("wl_compositor").expect("ERROR! crucial protocol wl_compositor not found"))?;
        WaylandMessage::check_messages(stream)?;

        Ok(
            Self { id }
        )
    }

    fn create_surface(&self, stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator) -> std::io::Result<WaylandSurface> {
        let new_id = id_alloc.alloc();
        let mut msg = vec![];

        u32le(&mut msg, new_id);

        WaylandMessage::new(self.id, 0, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(
            WaylandSurface { id: new_id }
        )
    }
}

struct XDGToplevel {
    id: u32,
    width: u32,
    height: u32
}

impl XDGToplevel {
    fn destroy(&self, stream: &mut UnixStream) -> std::io::Result<()>{
        let mut msg = vec![];
        WaylandMessage::new(self.id, 0, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(())
    } 

    fn set_title(&self, stream: &mut UnixStream,title: &str) -> std::io::Result<()>{
        let mut msg = vec![];

        string(&mut msg, title);

        WaylandMessage::new(self.id,2, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(())
    } 
    
    fn set_max_size(&self, stream: &mut UnixStream, width: i32, height: i32) -> std::io::Result<()> {
        let mut msg = vec![];
        msg.extend(&width.to_ne_bytes());
        msg.extend(&height.to_ne_bytes());
        WaylandMessage::new(self.id, 7, &msg, None).send(stream)?; 
        Ok(())
    }

    fn set_min_size(&self, stream: &mut UnixStream, width: i32, height: i32) -> std::io::Result<()> {
        let mut msg = vec![];
        msg.extend(&width.to_ne_bytes());
        msg.extend(&height.to_ne_bytes());
        WaylandMessage::new(self.id, 8, &msg, None).send(stream)?;
        Ok(())
    }
}

struct XDGSurface {
    id: u32
}

impl XDGSurface {
    fn get_toplevel(&self, stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator) -> std::io::Result<XDGToplevel> { 
        let new_id = id_alloc.alloc();
        let mut width = 0;
        let mut height = 0;
        let mut msg = vec![];
        
        u32le(&mut msg, new_id);
        
        WaylandMessage::new(self.id, 1, &msg,None).send(stream)?;
        
        Ok(
            XDGToplevel { id: new_id, width, height}
        )
    }
}

enum PixelFormat{
    Argb8888,
    Xrgb8888
}

impl PixelFormat {
    fn into_num(&self) -> u32 {
        match self {
            PixelFormat::Argb8888 => 0,
            PixelFormat::Xrgb8888 => 1
        }
    }
}

struct WaylandBuffer{
    id: u32,
    width: u32,
    height: u32,
    stride: u32
}

struct WaylandShmPool{
    id: u32,
    size: u32,
    fd: OwnedFd
}

impl WaylandShmPool{
    fn create_buffer(&self, stream: &mut UnixStream, 
                        id_alloc: &mut WaylandIdAllocator, width: u32, height: u32, 
                                stride: u32, offset: u32, format: PixelFormat) -> std::io::Result<WaylandBuffer> {
        
        let new_id = id_alloc.alloc();
        let mut msg = vec![];

        u32le(&mut msg, new_id);
        u32le(&mut msg, offset);
        u32le(&mut msg, width);
        u32le(&mut msg, height);
        u32le(&mut msg, stride);
        u32le(&mut msg, format.into_num());

        WaylandMessage::new(self.id, 0, &msg,None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(
            WaylandBuffer { id: new_id, width, height, stride }
        )   
    }
}

struct WaylandShm{
    id: u32
}

impl WaylandShm{
    fn new(stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, registry: &WaylandRegistry) -> std::io::Result<Self> {
        let id = registry.bind(stream, id_alloc, registry.search("wl_shm").expect("ERROR! crucial protocol wl_shm not found"))?;

        //let's not handle these formats for now
        
        WaylandMessage::check_messages(stream)?;

        Ok(
            Self { id }
        )
    }

    fn create_pool(&self, stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, size: u32) -> std::io::Result<WaylandShmPool> {
        let new_id = id_alloc.alloc();
        let mut msg = vec![];

        let file = memfd_create("wayland-shm", MemfdFlags::CLOEXEC)?;
        ftruncate(&file, size.into());
        
        u32le(&mut msg, new_id);
        u32le(&mut msg, size);

        WaylandMessage::new(self.id, 0, &msg, Some(file.try_clone()?)).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(
            WaylandShmPool{ id: new_id, size, fd: file }
        )
    }

}

struct WaylandWMBase {
    id: u32
}

impl WaylandWMBase {
    fn new(stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, registry: &WaylandRegistry) -> std::io::Result<Self> {
        let id = registry.bind(stream, id_alloc, registry.search("xdg_wm_base").expect("ERROR! crucial protocol xdg_wm_base not found"))?;
        WaylandMessage::check_messages(stream)?;

        Ok(
            Self { id }
        )
    }

    fn get_xdg_surface(&self, stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, surf: &WaylandSurface) -> std::io::Result<XDGSurface> {
        let new_id = id_alloc.alloc();
        let mut msg = vec![];
       
        u32le(&mut msg, new_id);
        u32le(&mut msg, surf.id);

        WaylandMessage::new(self.id, 2, &msg,None).send(stream)?;
        
        Ok(
            XDGSurface { id: new_id }
        )
    }

}

struct XDGDecorationManager {
    id: u32
}

impl XDGDecorationManager {
    fn new(stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, registry: &WaylandRegistry) -> std::io::Result<Self> {
        let global = registry.search("zxdg_decoration_manager_v1")
            .expect("compositor doesn't support xdg-decoration");
        let id = registry.bind(stream, id_alloc, global)?;
        WaylandMessage::check_messages(stream)?;
        Ok(Self { id })
    }

    fn get_toplevel_decoration(&self, stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator, toplevel: &XDGToplevel) -> std::io::Result<XDGToplevelDecoration> {
        let new_id = id_alloc.alloc();
        let mut msg = vec![];
        u32le(&mut msg, new_id);
        u32le(&mut msg, toplevel.id);

        WaylandMessage::new(self.id, 1, &msg, None).send(stream)?;
        WaylandMessage::check_messages(stream)?;

        Ok(XDGToplevelDecoration { id: new_id })
    }
}

struct XDGToplevelDecoration {
    id: u32
}

impl XDGToplevelDecoration {
    fn set_mode(&self, stream: &mut UnixStream, mode: u32) -> std::io::Result<()> {
        let mut msg = vec![];
        u32le(&mut msg, mode);
        WaylandMessage::new(self.id, 1, &msg, None).send(stream)?;
        WaylandMessage::check_messages(stream)?;
        Ok(())
    }
}
fn main() -> std::io::Result<()>{
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let display = std::env::var("WAYLAND_DISPLAY")
        .unwrap_or_else(|_| "wayland-0".to_string());
    let socket = format!("{}/{}", runtime, display);

    let mut id_alloc = WaylandIdAllocator::new();
    let mut stream = UnixStream::connect(socket)?;
   
    let reg = WaylandRegistry::get(&mut stream, &mut id_alloc)?;

    let win_width = 300;
    let win_height = 200;
    let win_stride = win_width * 4;
    let shm_pool_size = win_height * win_stride * 2;
    
    let prot_compositor = WaylandCompositor::new(&mut stream, &mut id_alloc, &reg)?;
    let prot_shm        = WaylandShm::new(&mut stream, &mut id_alloc, &reg)?;
    let prot_wm_base    = WaylandWMBase::new(&mut stream, &mut id_alloc, &reg)?;

    let pool = prot_shm.create_pool(&mut stream, &mut id_alloc, shm_pool_size)?;
    let buffer = pool.create_buffer(&mut stream, &mut id_alloc, win_width, win_height, win_stride, 0, PixelFormat::Xrgb8888)?;

    let mut mmap = unsafe { MmapMut::map_mut(&pool.fd)}?;
    for x in 0..win_width{
        for y in 0..win_height{

            let r = (((x as f32)/win_width as f32)*255.0) as u8;
            let g = (((y as f32)/win_width as f32)*255.0) as u8;

            mmap[(y*win_stride + x*4) as usize] = 0; // blue
            mmap[(y*win_stride + x*4 + 1) as usize] = g; // green
            mmap[(y*win_stride + x*4 + 2) as usize] = r; // red
            mmap[(y*win_stride + x*4 + 3) as usize] = 0; // nothing
        }
    }

    let surf    = prot_compositor.create_surface(&mut stream, &mut id_alloc)?;
    let xdgsurf = prot_wm_base.get_xdg_surface(&mut stream, &mut id_alloc, &surf)?;

    let mut toplevel = xdgsurf.get_toplevel(&mut stream, &mut id_alloc)?;
    
    toplevel.set_title(&mut stream, "643 LoC Wayland");
    toplevel.set_min_size(&mut stream, win_width as i32, win_height as i32);
    toplevel.set_max_size(&mut stream, win_width as i32, win_height as i32);
    let decoration_mgr = XDGDecorationManager::new(&mut stream, &mut id_alloc, &reg)?;
    let decoration = decoration_mgr.get_toplevel_decoration(&mut stream, &mut id_alloc, &toplevel)?;
    decoration.set_mode(&mut stream, 2)?;

    surf.commit(&mut stream);

    loop {
        match WaylandMessage::check_messages(&mut stream)? {
            None => (),
            Some(m) => {
                if m.object == xdgsurf.id && m.opcode == 0 {
                    WaylandMessage::new(xdgsurf.id, 4, &m.payload, None).send(&mut stream)?;
                    break;
                }
            }
        }
    }
    
    surf.attach_buffer(&mut stream, &buffer, 0, 0);
    surf.damage(&mut stream, 0, 0, u32::max_value(), u32::max_value());
    surf.commit(&mut stream);
    
    loop {
        match WaylandMessage::check_messages(&mut stream)? {
            None => (),
            Some(m) => {
                if m.object == prot_wm_base.id && m.opcode == 0 {
                    WaylandMessage::new(prot_wm_base.id, 3, &m.payload, None).send(&mut stream)?;
                    println!("pong!")
                } else if m.object == xdgsurf.id && m.opcode == 0 {
                    WaylandMessage::new(xdgsurf.id, 4, &m.payload, None).send(&mut stream)?;
                } else if m.object == toplevel.id && m.opcode == 0 {
                    if m.payload.len() < 4 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            "Malformed payload on toplevel configure event"
                        ));
                    }

                    toplevel.width  = u32::from_ne_bytes(m.payload[0..4].try_into().unwrap());
                    toplevel.height = u32::from_ne_bytes(m.payload[4..8].try_into().unwrap());
                    println!("got toplevel config request with width {} and height {}",toplevel.width, toplevel.height);
                } else if m.object == toplevel.id && m.opcode == 1 { 
                    println!("Close request; quitting!!!");
                    break;
                } else {
                    println!("UNHANDLED EVENT {} from {}", m.opcode, m.object);
                }
            }
        }
    }

    Ok(())
}
