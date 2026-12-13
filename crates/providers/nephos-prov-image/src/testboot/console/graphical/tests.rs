//! Drives the real RFB boot probe with a desktop and a line-editing bootloader.

use super::*;
use crate::builds::{TestResult, TestSignals};
use futures::channel::mpsc;
use tokio::io::{AsyncWriteExt, DuplexStream};

#[derive(Clone, Copy)]
enum Guest {
    Desktop,
    Bootloader,
}

#[tokio::test]
async fn an_unfocused_desktop_earns_basic_when_its_getty_appears() {
    assert_eq!(label(Guest::Desktop).await, TestResult::Basic);
}

#[tokio::test]
async fn a_bootloader_that_echoes_and_erases_input_fails() {
    assert_eq!(label(Guest::Bootloader).await, TestResult::Failed);
}

async fn label(guest: Guest) -> TestResult {
    let (sink, commands) = mpsc::channel(4);
    let (server, reader) = tokio::io::duplex(4096);
    let server = tokio::spawn(serve(guest, server, commands));
    let mut session = Rfb {
        reader,
        sink: sink.sink_map_err(io::Error::other),
        width: 0,
        height: 0,
    };
    session.initialize(Some("password")).await.unwrap();
    let booted = match tokio::time::timeout(Duration::from_secs(8), session.observe()).await {
        Ok(result) => result.unwrap(),
        Err(_) => false,
    };
    drop(session);
    server.await.unwrap();
    TestSignals {
        booted,
        console: true,
        ..TestSignals::default()
    }
    .label()
}

async fn serve(guest: Guest, mut server: DuplexStream, mut commands: mpsc::Receiver<Vec<u8>>) {
    let mut hello = b"RFB 003.008\n".to_vec();
    hello.extend([1, 2]); // VNC password security.
    hello.extend([0; 16]); // Challenge.
    hello.extend(0_u32.to_be_bytes());
    let (mut width, mut height) = (160_u16, 64_u16);
    hello.extend(width.to_be_bytes());
    hello.extend(height.to_be_bytes());
    hello.extend([0; 20]);
    server.write_all(&hello).await.unwrap();

    let mut text_console = false;
    let mut resized = false;
    let mut typed = 0;
    while let Some(command) = commands.next().await {
        if command.len() >= 8 && command[0] == 4 {
            for event in command
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|event| event[1] == 1)
            {
                let symbol = u32::from_be_bytes(event[4..8].try_into().unwrap());
                match (guest, symbol) {
                    (Guest::Desktop, 0xffc0)
                        if command.starts_with(&[
                            4, 1, 0, 0, 0, 0, 0xff, 0xe3, 4, 1, 0, 0, 0, 0, 0xff, 0xe9,
                        ]) =>
                    {
                        text_console = true;
                    }
                    (Guest::Bootloader, 0x78 | 0x7a) => typed += 1,
                    (Guest::Bootloader, 0xff08) => typed -= 1,
                    _ => {}
                }
            }
        }
        if command.len() != 10 || command[0] != 3 {
            continue;
        }
        if text_console && !resized {
            (width, height) = (120, 32);
            resized = true;
            server
                .write_all(&rectangle(width, height, DESKTOP_SIZE))
                .await
                .unwrap();
            continue;
        }
        let mut pixels = vec![[12, 12, 12, 0]; usize::from(width) * usize::from(height)];
        if text_console {
            draw_login(&mut pixels);
        } else if matches!(guest, Guest::Bootloader) {
            // Its command line reflects printable keys and backspaces.
            pixels[..typed * 32].fill([204, 204, 204, 0]);
        }
        server
            .write_all(&rectangle(width, height, 0))
            .await
            .unwrap();
        server.write_all(pixels.as_flattened()).await.unwrap();
    }
}

fn rectangle(width: u16, height: u16, encoding: i32) -> Vec<u8> {
    let mut response = vec![0, 0, 0, 1, 0, 0, 0, 0]; // One rectangle at (0, 0).
    response.extend(width.to_be_bytes());
    response.extend(height.to_be_bytes());
    response.extend(encoding.to_be_bytes());
    response
}

fn draw_login(pixels: &mut [[u8; 4]]) {
    // VGA16 raster of "example login: " on the virtual terminal.
    let rows = [
        0x000000000000000000000000000000_u128,
        0x000000000000000000000000000000,
        0x000000000038000038000018000000,
        0x000000000018000018000018000000,
        0x000000000018000018000000001800,
        0x7cc678ecdc187c00187c7638dc1800,
        0xc66c0cfe6618c60018c6cc18660000,
        0xfe387cd66618fe0018c6cc18660000,
        0xc038ccd66618c00018c6cc18660000,
        0xc038ccd66618c00018c6cc18661800,
        0xc66cccd66618c60018c6cc18661800,
        0x7cc676c67c3c7c003c7c7c3c660000,
        0x000000006000000000000c00000000,
        0x00000000600000000000cc00000000,
        0x00000000f000000000007800000000,
        0x000000000000000000000000000000,
    ];
    for (pixels, row) in pixels
        .as_chunks_mut::<120>()
        .0
        .iter_mut()
        .skip(16)
        .zip(rows)
    {
        for (x, pixel) in pixels.iter_mut().enumerate() {
            if row & (1 << (119 - x)) != 0 {
                *pixel = [204, 204, 204, 0];
            }
        }
    }
}
