# The voice model

Dub has its own voice model. It's 1.2 MB, sits inside `dub.exe` and runs on the processor, so the graphics card
stays free for the game. It only knows Dub's commands. Anything else you say is "nothing" to it, and it never writes
down what it hears.

How it works: the sound becomes a picture of pitches over time, small layers slide over that picture, and the answer
with the highest number wins. The numbers are in `src/commands.bin`, the code is `src/model.rs`.

It learned from:

- computer voices saying the commands: [Piper](https://github.com/OHF-Voice/piper1-gpl) with the
  [VCTK](https://datashare.ed.ac.uk/handle/10283/3443) voices (CC BY 4.0) and
  [Kokoro](https://huggingface.co/hexgrad/Kokoro-82M) (Apache 2.0)
- people reading aloud: [LibriSpeech](https://www.openslr.org/12) (CC BY 4.0)
- noise, music and room echoes: [MUSAN](https://www.openslr.org/17) and
  [simulated rooms](https://www.openslr.org/28)
- one real voice

It gets you wrong? Speak a bit slower and closer to the mic.

`test/` holds sounds for `cargo test`: 16 kHz, mono, 16 bit.
