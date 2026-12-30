# A phone call with the voice front

A program of its own for one call. The console lets the caller in, starts `call.py` and hands it the open connection (file 3) and one line of JSON (file 4); it ends with the call. The console takes this folder's `call.py` from the running release; `console.call_program` names another program in its place. `call.py --check` prints the first thing this computer lacks for a call, or nothing. No phone can call until its owner has set it up on it.

- `call.py`: SIP over the given connection, and the sound on a UDP port tied to `tailscale0`, from the caller's address alone. Python, standard library.
- `sound.py`: Opus (the system's libopus), G.711, and the guard against her own voice coming back through his microphone (`Leak`). A piece of his sound is taken out only when it has her course at the delay and the loss learned in this call, never because it is quieter than she is; until something is learned, nothing is. Her first words in a call decide it, so if he speaks right into those, he is heard 0.3 s later, once. Words of his that are no louder than a loud leak are lost.
- His sound is kept 60 ms before it is used, up to 200 ms while his packets come unevenly.
- `page.mjs`: runs the console's own `console_voice.js`, asked of the console at each call, in Node without a browser. All the turn taking is that script's. What stood in the lane when the call began counts as heard, except what the console says the dropped call never told (`voice/call`, event `kept`). It carries the few things of a browser the script uses; when the script begins to use another one, the call's log says `fault` with the line.
- `test_call.py`: `python3 -I test_call.py`.

What a stranger's app or a script can do is bounded: whoever asks and does not take the answers is dropped at 1 MB, sound is read 64 packets at a time, and a call ends `most_s` + 12 s after its start, whatever is sent. Node runs without files, programs, threads, addons and environment, and the console's script in a context of its own, which never gets the key: only text, numbers and bytes cross, no object of the program outside (the word `import` is taken out of the script for that). Should one cross after all, everything it hangs on is frozen (`--frozen-intrinsics`).

Needs on the hub: `python3` (3.12 or later), `node` (22.13 or later, the first on the console's `PATH`), `libopus.so.0`. The voice server's sound has to be 16-bit WAV, which is what the console asks it for.
Log (standard error): times and numbers, never words, never the key. The console keeps it in `run/calls.log` of its state folder (one old one, `calls.log.1`), with a line of its own when a call begins and ends.
