#![allow(unused)]
use std::{ 
    io::{Read, Write}, os::unix::net::UnixStream
};

fn u16le(buf: &mut Vec<u8>, x: u16) {
    buf.extend_from_slice(&x.to_ne_bytes());
}

fn u32le(buf: &mut Vec<u8>, x: u32) {
    buf.extend_from_slice(&x.to_ne_bytes());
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

        let object = u32::from_ne_bytes(header[0..4].try_into().unwrap());
        let opcode = u16::from_ne_bytes(header[4..6].try_into().unwrap());
        let size = u16::from_ne_bytes(header[6..8].try_into().unwrap());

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
}

#[derive(Debug)]
struct WaylandGlobal {
    num_name: u32,
    str_name: String,
    version: u32
}

impl WaylandGlobal {
    fn recv(stream: &mut UnixStream) -> std::io::Result<Self> {
        let response = WaylandMessage::recv(stream)?;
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
    globals: Vec<WaylandGlobal> 
}

impl WaylandRegistry {
    fn get(stream: &mut UnixStream, id_alloc: &mut WaylandIdAllocator) -> std::io::Result<Self> {
        let mut msg = Vec::new();
        u32le(&mut msg, id_alloc.alloc());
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
                Err(_) => break 'l
            }
        };

        stream.set_nonblocking(false)?;
        
        Ok(
            Self { globals }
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
    println!("{reg:?}");

    Ok(())
}
