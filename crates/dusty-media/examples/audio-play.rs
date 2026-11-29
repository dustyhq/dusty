//! Play an audio file on this machine, for manually checking the sound backend.

use std::thread;
use std::time::Duration;

use dusty_media::{AudioOutput, AudioPlayer};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os().nth(1).ok_or("Pass an audio file")?;
    let (player, info) = AudioPlayer::open(path);
    info.recv()??;
    player.play();
    while player.output() == AudioOutput::Pending && player.error().is_none() {
        thread::sleep(Duration::from_millis(5));
    }
    while player.is_playing() {
        thread::sleep(Duration::from_millis(5));
    }
    if let Some(error) = player.error() {
        return Err(error.into());
    }
    if player.output() == AudioOutput::None {
        return Err("No sound output found".into());
    }
    Ok(())
}
