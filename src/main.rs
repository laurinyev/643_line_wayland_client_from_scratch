#![allow(unused)]
use std::{ 
    io::{Read, Write}, os::unix::net::UnixStream
};

fn u16le(buf: &mut Vec<u8>, x: u16) {
    buf.extend_from_slice(&x.to_le_bytes());
}

fn u32le(buf: &mut Vec<u8>, x: u32) {
    buf.extend_from_slice(&x.to_le_bytes());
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
    payload: Vec<u8>
}

impl WaylandMessage {
    fn new(object: u32, opcode: u16, payload: &[u8]) -> Self {
        Self { object, opcode, payload: payload.to_vec() }
    }

    fn recv(stream: &mut UnixStream) -> std::io::Result<Self> {
        let mut header = [0u8; 8];
        stream.read_exact(&mut header)?;

        let object = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let opcode = u16::from_le_bytes(header[4..6].try_into().unwrap());
        let size = u16::from_le_bytes(header[6..8].try_into().unwrap());

        let mut payload = vec![0u8; size as usize - 8];
        stream.read_exact(&mut payload)?;
    
        Ok(Self { object, opcode, payload })
    }

    fn send(&self, stream: &mut UnixStream) -> std::io::Result<()> {
        let mut msg = Vec::new();

        u32le(&mut msg, self.object);
        u16le(&mut msg, self.opcode);  
        u16le(&mut msg, (self.payload.len() + 0x8) as u16);
       
        msg.extend(&self.payload);

        stream.write_all(&msg)?;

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
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e)
        };

        msg.handle()?;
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
        WaylandMessage::new(1, 1, &msg).send(stream)?;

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
        u32le(&mut msg, new_id);

        WaylandMessage::new(self.id, 0, &msg).send(stream)?;
        Ok(new_id)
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
}

fn main() -> std::io::Result<()>{
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let display = std::env::var("WAYLAND_DISPLAY")
        .unwrap_or_else(|_| "wayland-0".to_string());
    let socket = format!("{}/{}", runtime, display);

    let mut id_alloc = WaylandIdAllocator::new();
    let mut stream = UnixStream::connect(socket)?;
   
    let reg = WaylandRegistry::get(&mut stream, &mut id_alloc)?;

    let prot_compositor = WaylandCompositor::new(&mut stream, &mut id_alloc, &reg)?;

    Ok(())
}
