use std::{ 
    env::args, io::{Read, Write}, net::*, os::unix::net::UnixStream, process::exit
};

fn u16le(buf: &mut Vec<u8>, x: u16) {
    buf.extend_from_slice(&x.to_ne_bytes());
}

fn u32le(buf: &mut Vec<u8>, x: u32) {
    buf.extend_from_slice(&x.to_ne_bytes());
}

#[derive(Debug)]
struct Message {
    object: u32,
    opcode: u16,
    payload: Vec<u8>
}

impl Message {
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

fn main() -> std::io::Result<()>{
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let display = std::env::var("WAYLAND_DISPLAY")
        .unwrap_or_else(|_| "wayland-0".to_string());

    let socket = format!("{}/{}", runtime, display);

    let mut stream = UnixStream::connect(socket)?;
   
    Message::new(1, 1, &[2, 0, 0, 0]).send(&mut stream)?;

    let response = Message::recv(&mut stream)?;
    println!("{response:?}");

    Ok(())
}
