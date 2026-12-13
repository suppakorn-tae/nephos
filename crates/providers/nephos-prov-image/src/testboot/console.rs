//! Collects guest boot evidence from the guarded serial and graphical consoles.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use pve_client::{Error, PveClient};

use super::OpsResult;

pub(super) async fn observe(client: &PveClient, vmid: u32, deadline: Duration) -> OpsResult<bool> {
    let observe = async {
        let serial = console_result(login_prompt(client, vmid));
        let graphical = console_result(graphical_boot(client, vmid));
        tokio::pin!(serial, graphical);
        tokio::select! {
            found = &mut serial => if found? { Ok(true) } else { graphical.await },
            found = &mut graphical => if found? { Ok(true) } else { serial.await },
        }
    };
    match tokio::time::timeout(deadline, observe).await {
        Ok(result) => result,
        Err(_) => Ok(false),
    }
}

async fn console_result(probe: impl Future<Output = OpsResult<bool>>) -> OpsResult<bool> {
    match probe.await {
        Err(error @ Error::Guard(_)) => Err(error),
        Err(_) => Ok(false),
        Ok(found) => Ok(found),
    }
}

async fn graphical_boot(client: &PveClient, vmid: u32) -> OpsResult<bool> {
    // A VNC proxy can answer even at the firmware's no-boot-device screen.
    // Require disk reads consistent with loading a guest from the boot disk.
    const GUEST_BOOT_READ_BYTES: u64 = 1024 * 1024;
    while client.console_disk_reads(vmid).await? < GUEST_BOOT_READ_BYTES {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let ticket = client.vnc_ticket(vmid).await?;
    let mut console = client.open_console(vmid, &ticket).await?;
    let mut greeting = Vec::new();
    while greeting.len() < 12 {
        let Some(bytes) = console.next().await.transpose().map_err(console_error)? else {
            return Ok(false);
        };
        let needed = 12 - greeting.len();
        greeting.extend_from_slice(&bytes[..needed.min(bytes.len())]);
    }
    Ok(greeting.starts_with(b"RFB 003.") && greeting[11] == b'\n')
}

async fn login_prompt(client: &PveClient, vmid: u32) -> OpsResult<bool> {
    let ticket = client.term_ticket(vmid, Some(0)).await?;
    let mut socket = client.open_console(vmid, &ticket).await?;
    socket
        .send(format!("{}:{}\n", ticket.user(), ticket.ticket()).into_bytes())
        .await
        .map_err(console_error)?;
    let Some(first) = socket.next().await.transpose().map_err(console_error)? else {
        return Ok(false);
    };
    let Some(output) = first.strip_prefix(b"OK") else {
        return Ok(false);
    };

    let mut prompt = Prompt::default();
    if prompt.read(output) {
        return Ok(true);
    }
    // Ask an already booted getty to redraw its prompt.
    socket
        .send(b"0:1:\r".to_vec())
        .await
        .map_err(console_error)?;
    while let Some(bytes) = socket.next().await.transpose().map_err(console_error)? {
        if prompt.read(&bytes) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn console_error(error: std::io::Error) -> Error {
    Error::Console(error.to_string())
}

#[derive(Default)]
struct Prompt {
    line: Vec<u8>,
    truncated: bool,
}

impl Prompt {
    fn read(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            match byte {
                b'\r' | b'\n' => {
                    if self.is_login() {
                        return true;
                    }
                    self.line.clear();
                    self.truncated = false;
                }
                _ if self.line.len() == 256 => self.truncated = true,
                _ => self.line.push(byte),
            }
        }
        self.is_login()
    }

    fn is_login(&self) -> bool {
        if self.truncated {
            return false;
        }
        let line = self.line.trim_ascii();
        line == b"login:"
            || line.strip_suffix(b" login:").is_some_and(|host| {
                !host.is_empty()
                    && host
                        .iter()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::Prompt;

    #[test]
    fn requires_guest_prompt_and_handles_frames_split_mid_line() {
        let mut prompt = Prompt::default();
        assert!(!prompt.read(b"SeaBIOS\r\nBooting from Hard Disk...\r\n"));
        assert!(!prompt.read(b"No bootable device.\r\n"));
        assert!(!prompt.read(b"example lo"));
        assert!(prompt.read(b"gin: "));
    }
}
