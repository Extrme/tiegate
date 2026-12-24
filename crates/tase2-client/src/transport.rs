//! The plain TCP connections to a partner: we dial, or we wait to be called.

use std::io;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::session::Transport;

/// Connects to the partner.
#[derive(Debug)]
pub struct Dial {
    /// Host and port.
    pub address: String,
    pub timeout: Duration,
}

impl Transport for Dial {
    type Stream = TcpStream;

    async fn open(&mut self) -> io::Result<TcpStream> {
        let connecting = TcpStream::connect(self.address.as_str());
        let Ok(stream) = timeout(self.timeout, connecting).await else {
            let seconds = self.timeout.as_secs();
            let reason = format!("{} did not answer within {seconds} s", self.address);
            return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
        };
        let stream = stream?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}

/// Waits for the partner to connect and to ask for the association.
#[derive(Debug)]
pub struct Listen {
    listener: TcpListener,
}

impl Listen {
    /// The listener stays open for as long as the session runs.
    pub fn new(listener: TcpListener) -> Self {
        Self { listener }
    }
}

impl Transport for Listen {
    type Stream = TcpStream;

    async fn open(&mut self) -> io::Result<TcpStream> {
        let (stream, _) = self.listener.accept().await?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }

    fn called_by_partner(&self) -> bool {
        true
    }
}
