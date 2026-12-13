//! Probes an RFB console for a framebuffer response to guest keyboard input.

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
    // Disk activity rules out the usual firmware screen. QEMU's RFB server
    // stays alive even when the guest has crashed, so test guest input too.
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
        self.sink.send(vec![2, 0, 0, 1, 0, 0, 0, 0]).await // SetEncodings: Raw.
    }

    async fn observe(&mut self) -> io::Result<bool> {
        loop {
            if self.responsive().await? {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn responsive(&mut self) -> io::Result<bool> {
        let before = self.frame().await?;
        let first = self.echo(b'x', 8).await?;
        let erased = self.frame().await?;
        if difference(&before, &erased) > 64 || difference(&before, &first) < 192 {
            return Ok(false);
        }

        // Require a second, distinct echo after the display has settled.
        // A cursor blink, boot animation or panic screen is insufficient.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let settled = self.frame().await?;
        let second = self.echo(b'z', 14).await?;
        let erased_again = self.frame().await?;
        Ok(difference(&before, &settled) <= 64
            && difference(&settled, &erased_again) <= 64
            && difference(&settled, &second) >= 192
            && difference(&first, &second) >= 192)
    }

    async fn echo(&mut self, key: u8, count: usize) -> io::Result<Vec<[u8; 4]>> {
        const BACKSPACE: u32 = 0xff08;
        self.keys(u32::from(key), count).await?;
        let frame = self.frame().await;
        self.keys(BACKSPACE, count).await?;
        frame
    }

    async fn keys(&mut self, keysym: u32, count: usize) -> io::Result<()> {
        let mut keys = Vec::new();
        for _ in 0..count {
            for pressed in [1, 0] {
                keys.extend([4, pressed, 0, 0]); // KeyEvent.
                keys.extend(keysym.to_be_bytes());
            }
        }
        self.sink.send(keys).await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        Ok(())
    }

    async fn frame(&mut self) -> io::Result<Vec<[u8; 4]>> {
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
        for _ in 0..rectangles {
            let x = usize::from(self.reader.read_u16().await?);
            let y = usize::from(self.reader.read_u16().await?);
            let w = usize::from(self.reader.read_u16().await?);
            let h = usize::from(self.reader.read_u16().await?);
            require(self.reader.read_u32().await? == 0 && x + w <= width && y + h <= height)?;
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
        Ok(frame)
    }
}

fn require(valid: bool) -> io::Result<()> {
    if valid {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn difference(first: &[[u8; 4]], second: &[[u8; 4]]) -> usize {
    first
        .iter()
        .zip(second)
        .filter(|(a, b)| a[..3] != b[..3])
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    async fn responds(frames: &[u8]) -> bool {
        let mut input = b"RFB 003.008\n".to_vec();
        input.extend([1, 2]); // VNC password security.
        input.extend([0; 16]); // Challenge.
        input.extend(0_u32.to_be_bytes()); // Authentication succeeded.
        input.extend([0, 24, 0, 16]); // Display size.
        input.extend([0; 20]); // Server pixel format and empty name.
        for &pixel in frames {
            input.extend([0, 0, 0, 1]); // One raw rectangle.
            input.extend([0, 0, 0, 0, 0, 24, 0, 16, 0, 0, 0, 0]);
            input.extend([pixel; 24 * 16 * 4]);
        }
        let mut session = Rfb {
            reader: Cursor::new(input),
            sink: futures::sink::drain().sink_map_err(|never| match never {}),
            width: 0,
            height: 0,
        };
        session.initialize(Some("password")).await.unwrap();
        session.responsive().await.unwrap()
    }

    #[tokio::test]
    async fn a_static_panic_console_cannot_prove_boot() {
        assert!(!responds(&[1, 1, 1]).await);
    }

    #[tokio::test]
    async fn a_graphical_console_that_echoes_and_erases_input_proves_boot() {
        assert!(responds(&[0, 1, 0, 0, 2, 0]).await);
    }
}
