//! Codex app-server가 Unix 소켓 위에서 쓰는 WebSocket(RFC 6455)의 최소 구현.
//!
//! 같은 컴퓨터의 우리가 띄운 서버하고만 말한다. 필요한 것은 텍스트 메시지를
//! 주고받고 ping에 답하는 것뿐이라 비동기 런타임이 딸린 라이브러리를 들이지 않는다.

use std::io::{self, BufRead, Read, Write};

/// 대화 전체가 한 메시지로 올 수 있다. 그보다 크면 깨진 스트림으로 본다.
const MAX_MESSAGE: u64 = 256 * 1024 * 1024;

const TEXT: u8 = 1;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    Text(String),
    Ping(Vec<u8>),
    Close,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// 연결을 WebSocket으로 바꾼다. 응답의 `Sec-WebSocket-Accept`는 확인하지 않는다 —
/// 중간 캐시를 가려내는 값인데 여기에는 중간이 없다.
pub fn handshake(stream: &mut (impl BufRead + Write)) -> io::Result<()> {
    stream.write_all(
        b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
          Sec-WebSocket-Key: c3NodWItYWdlbnQtbGluaw==\r\nSec-WebSocket-Version: 13\r\n\r\n",
    )?;
    let mut status = String::new();
    stream.read_line(&mut status)?;
    if status.split_whitespace().nth(1) != Some("101") {
        return Err(invalid(&format!("WebSocket 연결을 거절했습니다: {}", status.trim())));
    }
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line.trim().is_empty() {
            return Ok(());
        }
    }
}

/// 다음 메시지. 조각난 메시지는 이어 붙이고 모르는 프레임은 건너뛴다.
pub fn read(stream: &mut impl Read) -> io::Result<Message> {
    let mut text: Vec<u8> = Vec::new();
    loop {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head)?;
        let (last, opcode) = (head[0] & 0x80 != 0, head[0] & 0x0f);
        let len = match head[1] & 0x7f {
            126 => {
                let mut n = [0u8; 2];
                stream.read_exact(&mut n)?;
                u16::from_be_bytes(n) as u64
            }
            127 => {
                let mut n = [0u8; 8];
                stream.read_exact(&mut n)?;
                u64::from_be_bytes(n)
            }
            n => n as u64,
        };
        if head[1] & 0x80 != 0 {
            return Err(invalid("서버가 마스크된 프레임을 보냈습니다."));
        }
        if len + text.len() as u64 > MAX_MESSAGE {
            return Err(invalid("메시지가 너무 큽니다."));
        }
        let mut payload = Vec::new();
        if stream.take(len).read_to_end(&mut payload)? as u64 != len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        match opcode {
            // 조각들 사이에 끼어든 ping에는 답하지 않는다. 답하러 돌아가면 모으던
            // 조각을 잃는다. 서버는 다음 ping을 또 보낸다.
            PING if text.is_empty() => return Ok(Message::Ping(payload)),
            CLOSE => return Ok(Message::Close),
            0 | TEXT => {
                text.extend(payload);
                if last {
                    return String::from_utf8(text)
                        .map(Message::Text)
                        .map_err(|_| invalid("메시지가 UTF-8이 아닙니다."));
                }
            }
            _ => {}
        }
    }
}

pub fn write_text(stream: &mut impl Write, text: &str) -> io::Result<()> {
    write(stream, TEXT, text.as_bytes())
}

pub fn write_pong(stream: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    write(stream, PONG, payload)
}

fn write(stream: &mut impl Write, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        n @ 0..=125 => frame.push(0x80 | n as u8),
        n @ 126..=0xffff => {
            frame.push(0x80 | 126);
            frame.extend((n as u16).to_be_bytes());
        }
        n => {
            frame.push(0x80 | 127);
            frame.extend((n as u64).to_be_bytes());
        }
    }
    // 클라이언트는 마스크를 꼭 붙여야 한다. 값은 중간 프록시를 속이는 공격을 막는
    // 용도라 프록시가 없는 소켓에서는 0이어도 된다. 0이면 본문이 그대로다.
    frame.extend([0u8; 4]);
    frame.extend(payload);
    stream.write_all(&frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        write(&mut frame, 0, payload).unwrap();
        frame[0] = first;
        frame[1] &= 0x7f;
        let mask = frame.len() - payload.len() - 4;
        frame.drain(mask..mask + 4);
        frame
    }

    #[test]
    fn messages_of_every_length_form_are_read_back() {
        for len in [0, 125, 126, 0xffff, 0x1_0000] {
            let text = "x".repeat(len);
            let frame = server_frame(0x81, text.as_bytes());
            assert_eq!(read(&mut frame.as_slice()).unwrap(), Message::Text(text), "{len}");
        }
    }

    #[test]
    fn fragments_are_joined_even_in_the_middle_of_a_character() {
        let (a, b) = "한글".as_bytes().split_at(4);
        let stream = [server_frame(0x01, a), server_frame(0x89, b"p"), server_frame(0x80, b)].concat();
        assert_eq!(read(&mut stream.as_slice()).unwrap(), Message::Text("한글".into()));
    }

    #[test]
    fn control_frames_and_broken_streams_are_told_apart() {
        assert_eq!(read(&mut server_frame(0x89, b"hi").as_slice()).unwrap(), Message::Ping(b"hi".into()));
        assert_eq!(read(&mut server_frame(0x88, b"").as_slice()).unwrap(), Message::Close);
        let cut = &server_frame(0x81, b"hello")[..4];
        assert_eq!(read(&mut &cut[..]).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        // 길이만 크게 적힌 프레임에 메모리를 내주지 않는다.
        let huge = [&[0x81, 127][..], &u64::MAX.to_be_bytes()[1..], &[0]].concat();
        assert!(read(&mut huge.as_slice()).is_err());
    }
}
