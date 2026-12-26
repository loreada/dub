//! The listening loop: the microphone's endless sound, cut into sentences and heard,
//! until `stop` is set. `dub voice --listen` and the panel's Voice button share it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::model::Model;
use crate::voice::{Said, Splitter};
use crate::wasapi::Microphone;

/// Opens the microphone and listens with Dub's own model: every finished sentence is
/// handed to `heard` as (the command, None for other talk, the ms the hearing took). It
/// ends within 100 ms of `stop`, or after the sentence it is hearing. Failing to
/// open at the start is the returned error. A microphone lost later is searched for
/// every second, and that search ends on `stop` too.
pub fn listen(
    stop: &AtomicBool,
    mut heard: impl FnMut(Option<(&'static str, Said)>, u128),
) -> anyhow::Result<()> {
    let model = Model::new();
    let mut splitter = Splitter::new();
    let mut mic = open_microphone()?;
    println!("listening, Ctrl+C ends it");

    let mut tick = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match mic.read() {
            Ok(samples) => {
                for piece in splitter.push(&samples) {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let start = Instant::now();
                    let said = model.hear(&piece);
                    heard(said, start.elapsed().as_millis());
                }
            }
            Err(e) => {
                // A headset unplugged while it listens: say so and open the new default
                // microphone, trying again every second. The search ends on stop too.
                println!("the microphone went away ({e}); looking for a new one");
                loop {
                    for _ in 0..10 {
                        if stop.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    match open_microphone() {
                        Ok(fresh) => {
                            mic = fresh;
                            // A new splitter: half a sentence and the background noise
                            // of the old microphone must not go on into the new one.
                            splitter = Splitter::new();
                            break;
                        }
                        Err(e) => println!("no microphone yet ({e})"),
                    }
                }
            }
        }
        // Every 50 ms: read, push, hear.
        let waited = tick.elapsed();
        if waited < Duration::from_millis(50) {
            std::thread::sleep(Duration::from_millis(50) - waited);
        }
        tick = Instant::now();
    }
}

/// Opens the default microphone, with a plain message for the two ways it is missing:
/// no device at all, and one blocked in Windows' privacy settings.
pub fn open_microphone() -> anyhow::Result<Microphone> {
    match Microphone::new() {
        Ok(mic) => Ok(mic),
        Err(e) => {
            let hr = e.code().0 as u32;
            match hr {
                0x80070005 => anyhow::bail!("the microphone is blocked in Windows' privacy settings"),
                // 0x80070490 is "not found": GetDefaultAudioEndpoint gives it when there
                // is no capture device at all. (0x88890004 is AUDCLNT_E_DEVICE_INVALIDATED,
                // an unplugged one, which arrives through read instead.)
                0x80070490 => anyhow::bail!("no microphone was found"),
                _ => Err(anyhow::Error::new(e).context("the microphone could not be opened")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_becomes_the_right_commands() {
        // The way from the microphone to the command, with a file in place of the microphone.
        let mut stream = vec![0f32; 16000];
        for name in ["dub-record-five-minutes", "talk", "dub-stop", "dub-save-that", "clicks", "dub-screenshot"] {
            stream.extend(crate::voice::test_file(&format!("{name}.wav")));
            stream.extend(vec![0f32; 16000]);
        }
        let model = Model::new();
        let got: Vec<Said> = Splitter::new().push(&stream).iter().filter_map(|p| Some(model.hear(p)?.1)).collect();
        assert_eq!(got, [Said::Record(Some(300)), Said::Stop, Said::Save(30), Said::Shot]);
    }
}