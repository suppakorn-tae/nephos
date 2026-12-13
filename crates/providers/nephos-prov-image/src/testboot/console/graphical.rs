//! Probes the graphical console for a Linux virtual-terminal login prompt.

mod login;
#[cfg(test)]
mod tests;

use std::{io, time::Duration};

use des::{
    Des,
    cipher::{BlockCipherEncrypt, KeyInit},
};
use futures::{Sink, SinkExt, StreamExt, TryStreamExt};
use pve_client::PveClient;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::{bytes::Bytes, io::StreamReader};

use super::{OpsResult, console_error};

pub(super) async fn observe(client: &PveClient, vmid: u32) -> OpsResult<bool> {
    // Wait for boot disk activity before opening the console.
    while client.console_disk_reads(vmid).await? < 1024 * 1024 {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let ticket = client.vnc_ticket(vmid).await?;
    let (sink, stream) = client.open_console(vmid, &ticket).await?.split();
    let reader = StreamReader::new(stream.map_ok(Bytes::from));
    let mut session = Rfb {
        reader,
        sink,
        width: 0,
        height: 0,
    };
    session
        .initialize(ticket.password())
        .await
        .map_err(console_error)?;
    session.observe().await.map_err(console_error)
}

struct Rfb<R, W> {
    reader: R,
    sink: W,
    width: u16,
    height: u16,
}

const DESKTOP_SIZE: i32 = -223;

impl<R: AsyncRead + Unpin, W: Sink<Vec<u8>, Error = io::Error> + Unpin> Rfb<R, W> {
    async fn initialize(&mut self, password: Option<&str>) -> io::Result<()> {
        let mut greeting = [0; 12];
        self.reader.read_exact(&mut greeting).await?;
        require(matches!(&greeting, b"RFB 003.007\n" | b"RFB 003.008\n"))?;
        self.sink.send(greeting.to_vec()).await?;
        let count = self.reader.read_u8().await?;
        let mut security = vec![0; usize::from(count)];
        self.reader.read_exact(&mut security).await?;
        // Proxmox provides an ephemeral VNC password in the guarded ticket.
        let password = password
            .filter(|_| security.contains(&2))
            .ok_or(io::ErrorKind::InvalidData)?;
        self.sink.send(vec![2]).await?;
        let mut challenge = [0; 16];
        self.reader.read_exact(&mut challenge).await?;
        let mut key = [0; 8];
        for (byte, &character) in key.iter_mut().zip(password.as_bytes()) {
            *byte = character.reverse_bits();
        }
        let cipher = Des::new(&key.into());
        for block in challenge.as_chunks_mut::<8>().0 {
            cipher.encrypt_block(block.into());
        }
        self.sink.send(challenge.to_vec()).await?;
        require(self.reader.read_u32().await? == 0)?;
        self.sink.send(vec![1]).await?; // Shared ClientInit.
        self.width = self.reader.read_u16().await?;
        self.height = self.reader.read_u16().await?;
        let mut format = [0; 16];
        self.reader.read_exact(&mut format).await?;
        let name_len = self.reader.read_u32().await?;
        require(name_len <= 4096)?;
        self.reader
            .read_exact(&mut vec![0; name_len as usize])
            .await?;
        // SetPixelFormat: 32-bit little-endian RGB with 8 bits per channel.
        self.sink
            .send(vec![
                0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0,
            ])
            .await?;
        // Raw pixels and resolution changes when switching virtual terminals.
        let mut encodings = vec![2, 0, 0, 2, 0, 0, 0, 0];
        encodings.extend(DESKTOP_SIZE.to_be_bytes());
        self.sink.send(encodings).await
    }

    async fn observe(&mut self) -> io::Result<bool> {
        loop {
            if let Some(frame) = self.frame().await?
                && login::visible(&frame, usize::from(self.width), usize::from(self.height))
            {
                return Ok(true);
            }
            // A running Linux desktop can bring up a getty on tty3 even
            // when there is no focused input field on the desktop.
            self.switch_to_text_console().await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn switch_to_text_console(&mut self) -> io::Result<()> {
        const CHORD: [u32; 3] = [0xffe3, 0xffe9, 0xffc0]; // Control_L, Alt_L, F3.
        let mut keys = Vec::new();
        for (pressed, symbols) in [(1, CHORD), (0, [CHORD[2], CHORD[1], CHORD[0]])] {
            for keysym in symbols {
                keys.extend([4, pressed, 0, 0]); // KeyEvent.
                keys.extend(keysym.to_be_bytes());
            }
        }
        self.sink.send(keys).await
    }

    async fn frame(&mut self) -> io::Result<Option<Vec<[u8; 4]>>> {
        let (width, height) = (usize::from(self.width), usize::from(self.height));
        let pixels = width * height;
        require((1..=4096 * 2160).contains(&pixels))?;
        let mut request = vec![3, 0, 0, 0, 0, 0]; // Full FramebufferUpdateRequest.
        request.extend(self.width.to_be_bytes());
        request.extend(self.height.to_be_bytes());
        self.sink.send(request).await?;
        let kind = loop {
            let kind = self.reader.read_u8().await?;
            if kind != 2 {
                // Bell may accompany an ignored key.
                break kind;
            }
        };
        require(kind == 0)?;
        self.reader.read_u8().await?; // Padding.
        let rectangles = self.reader.read_u16().await?;
        let mut frame = vec![[0; 4]; pixels];
        let mut filled = 0;
        for rectangle in 0..rectangles {
            let x = usize::from(self.reader.read_u16().await?);
            let y = usize::from(self.reader.read_u16().await?);
            let w = usize::from(self.reader.read_u16().await?);
            let h = usize::from(self.reader.read_u16().await?);
            let encoding = self.reader.read_i32().await?;
            if encoding == DESKTOP_SIZE {
                require(x == 0 && y == 0 && rectangle + 1 == rectangles)?;
                self.width = w as u16;
                self.height = h as u16;
                return Ok(None);
            }
            require(encoding == 0 && x + w <= width && y + h <= height)?;
            filled += w * h;
            require(filled <= pixels)?;
            for row in y..y + h {
                let start = row * width + x;
                self.reader
                    .read_exact(frame[start..start + w].as_flattened_mut())
                    .await?;
            }
        }
        require(filled == pixels)?;
        Ok(Some(frame))
    }
}
fn require(valid: bool) -> io::Result<()> {
    if valid {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}
