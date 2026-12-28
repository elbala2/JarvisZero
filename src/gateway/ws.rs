//! WebSocket (RFC 6455), lo justo para el gateway: mensajes de texto, ping/pong y cierre. Lectura y
//! escritura son independientes, así que un hilo puede leer mientras otro escribe por el mismo socket.

use base64::Engine;
use sha1::Digest;
use std::io::{self, Read, Write};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Tamaño máximo de un mensaje (los del protocolo son pequeños).
/// Cabe un turno con unas cuantas fotos (en base64) adjuntas.
pub const MAX_MESSAGE: usize = 8 << 20;

/// La respuesta a `Sec-WebSocket-Key`.
pub fn accept_key(key: &str) -> String {
    let digest = sha1::Sha1::digest(format!("{}{GUID}", key.trim()).as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

#[derive(Debug, PartialEq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    /// Con el código, si lo trae.
    Close(Option<u16>),
}

const CONT: u8 = 0x0;
pub const TEXT: u8 = 0x1;
const BINARY: u8 = 0x2;
pub const CLOSE: u8 = 0x8;
const PING: u8 = 0x9;
pub const PONG: u8 = 0xA;

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

/// Lee un marco: (fin, código, datos ya desenmascarados). El servidor exige máscara al cliente.
fn read_frame(r: &mut impl Read, require_mask: bool) -> io::Result<(bool, u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    r.read_exact(&mut head)?;
    let fin = head[0] & 0x80 != 0;
    let opcode = head[0] & 0x0F;
    let masked = head[1] & 0x80 != 0;
    if head[0] & 0x70 != 0 {
        return Err(invalid("bits reservados"));
    }
    if require_mask && !masked {
        return Err(invalid("el cliente debe enmascarar"));
    }
    let len = match head[1] & 0x7F {
        126 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            u16::from_be_bytes(b) as u64
        }
        127 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            u64::from_be_bytes(b)
        }
        n => n as u64,
    };
    if len > MAX_MESSAGE as u64 {
        return Err(invalid("mensaje demasiado grande"));
    }
    let mut mask = [0u8; 4];
    if masked {
        r.read_exact(&mut mask)?;
    }
    let mut data = vec![0u8; len as usize];
    r.read_exact(&mut data)?;
    if masked {
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok((fin, opcode, data))
}

/// Lector de mensajes: junta los fragmentos (los de control pueden ir entre medias sin perderlos).
pub struct Reader<R> {
    inner: R,
    require_mask: bool,
    buffer: Vec<u8>,
    kind: Option<u8>,
}

impl<R: Read> Reader<R> {
    /// `require_mask`: el servidor exige que el cliente enmascare.
    pub fn new(inner: R, require_mask: bool) -> Self {
        Reader {
            inner,
            require_mask,
            buffer: Vec::new(),
            kind: None,
        }
    }

    pub fn next(&mut self) -> io::Result<Message> {
        loop {
            let (fin, opcode, data) = read_frame(&mut self.inner, self.require_mask)?;
            match opcode {
                PING => return Ok(Message::Ping(data)),
                PONG => return Ok(Message::Pong),
                CLOSE => {
                    return Ok(Message::Close(
                        (data.len() >= 2).then(|| u16::from_be_bytes([data[0], data[1]])),
                    ));
                }
                TEXT | BINARY if self.kind.is_none() => self.kind = Some(opcode),
                CONT if self.kind.is_some() => {}
                _ => return Err(invalid("marco inesperado")),
            }
            self.buffer.extend(data);
            if self.buffer.len() > MAX_MESSAGE {
                return Err(invalid("mensaje demasiado grande"));
            }
            if fin {
                let buffer = std::mem::take(&mut self.buffer);
                return match self.kind.take() {
                    Some(TEXT) => String::from_utf8(buffer)
                        .map(Message::Text)
                        .map_err(|_| invalid("texto no UTF-8")),
                    _ => Ok(Message::Binary(buffer)),
                };
            }
        }
    }
}

/// Escribe un marco completo. `mask` solo para el lado cliente (pruebas).
pub fn write_frame(
    w: &mut impl Write,
    opcode: u8,
    payload: &[u8],
    mask: Option<[u8; 4]>,
) -> io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    let bit = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => frame.push(bit | n as u8),
        n if n <= u16::MAX as usize => {
            frame.push(bit | 126);
            frame.extend((n as u16).to_be_bytes());
        }
        n => {
            frame.push(bit | 127);
            frame.extend((n as u64).to_be_bytes());
        }
    }
    match mask {
        Some(m) => {
            frame.extend(m);
            frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ m[i % 4]));
        }
        None => frame.extend(payload),
    }
    w.write_all(&frame)?;
    w.flush()
}

pub fn write_text(w: &mut impl Write, text: &str) -> io::Result<()> {
    write_frame(w, TEXT, text.as_bytes(), None)
}

pub fn write_close(w: &mut impl Write, code: u16, reason: &str) -> io::Result<()> {
    let mut payload = code.to_be_bytes().to_vec();
    payload.extend(reason.as_bytes().iter().take(120));
    write_frame(w, CLOSE, &payload, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_clave_del_rfc() {
        // Ejemplo de la RFC 6455, §1.3.
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ida_y_vuelta_con_mascara_y_fragmentos() {
        // A trozos: «ad» + ping + «iós».
        let mut buf = Vec::new();
        let mut first = Vec::new();
        write_frame(&mut first, TEXT, b"ad", Some([9, 8, 7, 6])).unwrap();
        first[0] &= 0x7F; // sin FIN
        buf.extend(first);
        write_frame(&mut buf, PING, b"x", Some([1, 1, 1, 1])).unwrap();
        let mut last = Vec::new();
        write_frame(&mut last, CONT, "iós".as_bytes(), Some([5, 5, 5, 5])).unwrap();
        buf.extend(last);
        let mut r = Reader::new(&buf[..], true);
        // El ping llega antes porque va entre fragmentos; luego el texto entero.
        assert_eq!(r.next().unwrap(), Message::Ping(b"x".to_vec()));
        assert_eq!(r.next().unwrap(), Message::Text("adiós".into()));
        let mut buf2 = Vec::new();
        write_frame(&mut buf2, TEXT, &vec![b'a'; 70_000], Some([1, 2, 3, 4])).unwrap();
        assert_eq!(
            Reader::new(&buf2[..], true).next().unwrap(),
            Message::Text("a".repeat(70_000))
        );
        let mut close = Vec::new();
        write_close(&mut close, 4401, "token").unwrap();
        assert_eq!(
            Reader::new(&close[..], false).next().unwrap(),
            Message::Close(Some(4401))
        );
        // Sin máscara desde el cliente: no.
        let mut plain = Vec::new();
        write_text(&mut plain, "x").unwrap();
        assert!(Reader::new(&plain[..], true).next().is_err());
    }
}
