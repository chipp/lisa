use std::io;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// A Modbus TCP client that reconnects after a failed or interrupted transaction.
pub struct Client {
    address: String,
    unit: u8,
    stream: Option<TcpStream>,
}

impl Client {
    pub fn new(address: String, unit: u8) -> Self {
        Self {
            address,
            unit,
            stream: None,
        }
    }

    async fn request(&mut self, pdu: &[u8]) -> io::Result<Vec<u8>> {
        // Taking ownership also closes the connection if this future is cancelled.
        let mut stream = self.stream.take();
        let result = timeout(Duration::from_secs(2), self.exchange(pdu, &mut stream))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Modbus request timed out"))
            .and_then(|result| result);
        if result.is_ok() {
            self.stream = stream;
        }
        result
    }

    async fn exchange(&self, pdu: &[u8], stream: &mut Option<TcpStream>) -> io::Result<Vec<u8>> {
        if stream.is_none() {
            *stream = Some(TcpStream::connect(&self.address).await?);
        }
        let stream = stream.as_mut().expect("connection established");
        let length = (pdu.len() + 1) as u16;
        let mut request = vec![0, 1, 0, 0, (length >> 8) as u8, length as u8, self.unit];
        request.extend_from_slice(pdu);
        stream.write_all(&request).await?;
        let mut header = [0; 7];
        stream.read_exact(&mut header).await?;
        let len = u16::from_be_bytes([header[4], header[5]]) as usize;
        if header[..4] != [0, 1, 0, 0] || header[6] != self.unit || !(2..=254).contains(&len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Modbus header",
            ));
        }
        let mut response = vec![0; len - 1];
        stream.read_exact(&mut response).await?;
        if response[0] == pdu[0] | 0x80 {
            return Err(io::Error::other(format!(
                "Modbus exception: {:?}",
                response.get(1)
            )));
        }
        if response[0] != pdu[0] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected Modbus function",
            ));
        }
        Ok(response)
    }

    pub async fn read_coil(&mut self, address: u16) -> io::Result<bool> {
        let [hi, lo] = address.to_be_bytes();
        let response = self.request(&[1, hi, lo, 0, 1]).await?;
        match response.as_slice() {
            [1, 1, value] => Ok(value & 1 != 0),
            _ => {
                self.stream = None;
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid coil response",
                ))
            }
        }
    }

    pub async fn read_holding_register(&mut self, address: u16) -> io::Result<u16> {
        let [hi, lo] = address.to_be_bytes();
        let response = self.request(&[3, hi, lo, 0, 1]).await?;
        match response.as_slice() {
            [3, 2, hi, lo] => Ok(u16::from_be_bytes([*hi, *lo])),
            _ => {
                self.stream = None;
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid register response",
                ))
            }
        }
    }

    pub async fn write_coil(&mut self, address: u16, value: bool) -> io::Result<()> {
        self.write(5, address, if value { 0xff00 } else { 0 }).await
    }

    pub async fn write_holding_register(&mut self, address: u16, value: u16) -> io::Result<()> {
        self.write(6, address, value).await
    }

    async fn write(&mut self, function: u8, address: u16, value: u16) -> io::Result<()> {
        let [a, b] = address.to_be_bytes();
        let [c, d] = value.to_be_bytes();
        let request = [function, a, b, c, d];
        if self.request(&request).await? != request {
            self.stream = None;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid write response",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn exchanges_and_validates_modbus_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            for (expected, response) in [
                (vec![1, 0, 0, 0, 1], vec![1, 1, 1]),
                (vec![3, 0, 2, 0, 1], vec![3, 2, 0, 3]),
                (vec![5, 0, 0, 0xff, 0], vec![5, 0, 0, 0xff, 0]),
                (vec![6, 0, 2, 0, 2], vec![0x86, 2]),
            ] {
                let mut request = [0; 12];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(&request[..7], &[0, 1, 0, 0, 0, 6, 1]);
                assert_eq!(&request[7..], expected);
                let len = (response.len() + 1) as u8;
                socket.write_all(&[0, 1, 0, 0, 0, len, 1]).await.unwrap();
                socket.write_all(&response).await.unwrap();
            }
        });
        let mut client = Client::new(address, 1);
        assert!(client.read_coil(0).await.unwrap());
        assert_eq!(client.read_holding_register(2).await.unwrap(), 3);
        client.write_coil(0, true).await.unwrap();
        assert!(client.write_holding_register(2, 2).await.is_err());
        server.await.unwrap();
    }
    #[tokio::test]
    async fn reconnects_after_response_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let mut request = [0; 12];
            first.read_exact(&mut request).await.unwrap();
            let (mut second, _) = listener.accept().await.unwrap();
            second.read_exact(&mut request).await.unwrap();
            second
                .write_all(&[0, 1, 0, 0, 0, 4, 1, 1, 1, 1])
                .await
                .unwrap();
        });
        let mut client = Client::new(address, 1);
        let error = client.read_coil(0).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "Modbus request timed out");
        assert!(client.read_coil(0).await.unwrap());
        server.await.unwrap();
    }
}
