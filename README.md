# Dub

A tiny game recorder for Windows. Hit a key or say "Dub, save that" and the last moments of your game
are a video.

![The panel over a game](docs/recording.png)

- **Never miss it.** Start a game and Dub quietly keeps the last 2 minutes. Close the game and it stops.
- **Just say it.** Voice commands run on your PC, no internet needed.
- **Stay in the game.** Ctrl+Alt+D opens the panel on top; your game stays visible behind it.
- **Private.** No account, no tracking, no networking code at all. Your mic is never recorded.

Also does normal recordings, screenshots, and volume sliders for every app.

## Get it

You need Windows 11, [Rust](https://rustup.rs) and a graphics card that can encode H.264. In PowerShell:

```powershell
git clone https://github.com/loreada/dub
cd dub
cargo build --release --locked
powershell -ExecutionPolicy Bypass -File install.ps1
```

Open Dub from the Start menu, then press Ctrl+Alt+D. Videos land in `Videos\Dub`.

There's no download anywhere. If someone offers you a ready-made Dub, it's not from here.

## Say it

Turn on Voice commands in the panel first.

| Say | What happens |
|---|---|
| "Dub, save that" | saves the last 30 seconds |
| "Dub, save 1 minute" | saves the last minute; 2 is the most |
| "Dub, record 5 minutes" | records that long |
| "Dub, record until I stop" | does what it says, for 5 minutes at most |
| "Dub, stop" | stops and saves |
| "Dub, screenshot" | takes a screenshot |

Lengths it knows: 10, 15, 20, 30, 45, 60 or 90 seconds, and 1 to 5 minutes.

## Good to know

- It spots games on Windows' own game list, and Steam games that fill the screen. For anything else, turn
  automatic off in the panel's settings and start background recording yourself.
- It records everything your PC plays, voice chat too. Don't want that? Turn Sound off in the panel first;
  what's already recorded keeps its sound.
- The last 2 minutes sit in `%TEMP%\dub\clips` until you save, and are deleted when background recording stops. After a
  crash or a shutdown they go the next time Dub starts.
- With voice on, anyone your mic hears can use it, even through your speakers.
- Clips can run up to 10 seconds longer than you asked. Shorter if Dub wasn't recording all that time.
- PC goes to sleep? The recording ends there. Background recording picks up again after.
- Panel makes your game flicker? Turn off "minimize when it loses focus" in the game if it has that. In
  Deadlock, close the game and set `"setting.fullscreen_min_on_focus_loss" "0"` in `video.txt`.
- No need to run it as administrator, so don't.
- Prefer a terminal? `dub.exe --help` in `%LOCALAPPDATA%\Programs\Dub`.
- Updating? Run `& "$env:LOCALAPPDATA\Programs\Dub\dub.exe" panel --stop`, `git pull`, then build and install again.

[MIT](LICENSE) licensed. Dub has its own [voice model](voice/README.md).
