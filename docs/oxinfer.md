# oxinfer

[oxinfer](https://github.com/KarpelesLab/oxinfer) is a local inference server
that serves the OpenAI API and much besides: images, speech, transcription,
embeddings, voice isolation, video. When one is among the providers — a
`[[provider]]`, the `env` endpoint (`ATELIER_BASE_URL`), or the server
`atelier --local` runs — atelier finds it at startup (it answers
`GET /api/web/info` with `"oxinfer": true`) and offers the agent tools for
what it does besides chat. Without one, those tools are not offered.

```toml
[oxinfer]
provider = "gpu"        # which provider, when several are oxinfer servers
speech = "isaiahbjork/orpheus-3b-0.1-ft-Q4_K_M-GGUF:Q4_K_M"
transcription = "openai/whisper-small"
embedding = "BAAI/bge-small-en-v1.5"
video = "Lightricks/LTX-2.5"
isolation = "inworld/voice-isolator"
```

A tool's model is the one its call names, else the one `[oxinfer]` names
for its kind, else the server's best of that kind: loaded somewhere in its
cluster, else being loaded, else on a member's disk. atelier never picks a
model nobody has. A call whose model would have to be downloaded — one the
agent named, or `[oxinfer]` does, that is on no member yet — **asks for
approval first**, and the prompt says which model and how big
(`⚠ openai/whisper-base is not on oxinfer 0.0.27 on shiro (gpu) yet: this
downloads it (0.3 GB)`, the size from the server's catalog). With a key that
may not download (a user key), such a call fails saying so instead. Every
other call runs without asking: these tools read and write files of the
project only.

## Audio, video and embeddings

| Tool | What it does | Writes |
|------|--------------|--------|
| `speech` | text to speech, a WAV file | the WAV (default `speech.wav` at the root, numbered past existing files) |
| `transcribe` | speech in an audio or video file to text, timestamped segments, or SRT / VTT subtitles; `translate` into English | only with `output` |
| `isolate_voice` | a recording split into its voice and its background | `<name>.voice.wav`, `<name>.background.wav` beside the input |
| `video_generate` | starts a video job on the server; returns its id at once | nothing (the server works) |
| `video_job` | a job's status, a wait for it to end, cancel, delete, list; `download` saves the finished video (or its soundtrack, or first frame) | with `download` |
| `semantic_search` | the project's files ranked against a question by meaning | nothing in the project (a cache in atelier's state directory) |

Their parameters are in [Built-in tools](tools.md#oxinfer-audio-video-and-embeddings).

**Speech.** `POST /v1/audio/speech`, as WAV. `list_voices: true` lists the
model's voices (`GET /v1/audio/voices`, which loads the model); a call with a
voice the model does not have fails with the list. Orpheus, ZONOS3-Mini,
Fish Audio Drama 3, Audio8 TTS and LFM3-Omni speak on oxinfer; a GGUF
repository is named with its file, `org/name:QUANT` (the server's error
lists them).

**Transcription.** `POST /v1/audio/transcriptions` (or `/translations`), the
file sent as multipart — any format the server decodes, video included.
`format`: `text` (the default), `segments` (`[0:01.20 → 0:03.60] text` lines
after the language and length, from `verbose_json`), `srt` or `vtt`.
`language` and `prompt` are passed on.

**Voice isolation.** `POST /v1/audio/isolations`: both parts at once (as
JSON, 32-bit float WAVs at 48 kHz), or `keep` one (a 16-bit WAV). oxinfer
0.0.27 lists `inworld/voice-isolator` in its catalog but cannot fetch it on
request ("no safetensors or pytorch_model.bin weights found"): a server
started with `--model vi=inworld/voice-isolator` has it.

Demucs (stem separation) has no endpoint in oxinfer yet, so there is no
tool for it.

**Video.** A video takes minutes to hours, so it is a job on the server
(`/v1/videos`, OpenAI's videos API) rather than a call that blocks — the
same shape as `bash`'s background jobs and `bash_output`. `video_generate`
sends the prompt, `seconds`, `size`, `seed`, `steps`, `format` (`mp4`,
`webm`, `avi`) and images of the project as first and last frames (as
`data:` URLs), and answers the job's id. `video_job` then follows it:
`status`; `wait` (polls every 5 s until it ends, up to `timeout` seconds,
600 by default, 3600 at most; one still running is said so); `download`
(`variant` `video`, `audio` as WAV, `thumbnail` as PNG; default path
`<id>.mp4` at the root); `cancel`; `delete`; `list`. The status line names
the stage (`downloading` with the file and bytes, `loading`, `generating`
with the step) and the time spent. The server keeps a finished job's files
for an hour. Video models are 40 GB and more: one is never picked unless a
member has it, and naming one that none has asks first, as any download.

**Semantic search.** An embedding model's vectors are no use to the agent
as numbers, so they are offered as a search instead: `semantic_search`
finds "where are failed requests retried" in code that never says "retry",
where `grep` needs the word. The files under `paths` (default: the whole
project; `.gitignore` respected, hidden files and files over 512 KiB left
out, `glob` to narrow) are cut into chunks of at most 40 lines and about
1500 bytes, each embedded with its path; the query's vector ranks them by
cosine similarity, and the best `top_k` (default 8, at most 30) come back
as `path:start-end (score)` with their first lines. The vectors are kept in
`embeddings/<model>.bin` in the project's [state directory](sessions.md#where-atelier-keeps-a-projects-state), by
the chunk's text: a later search embeds only the chunks that changed, so
the first search of a large tree is the one that costs (a search stops at
20 000 chunks and says so). Small models do: all-MiniLM-L6-v2 (0.1 GB) and
bge-small-en-v1.5 (0.1 GB) embed thousands of chunks a second on a GPU.

Tried against oxinfer 0.0.27 on a CUDA machine, 2026-12-01: Orpheus Q4
spoke "The quick brown fox jumps over the lazy dog." into a 3-second WAV,
whisper-tiny gave the same words back (as text, segments and VTT), and
all-MiniLM-L6-v2 put the right file first for two questions with none of
their words; a model run through atelier itself (`atelier -p`) was refused
the download of `openai/whisper-base` with the prompt naming its 0.3 GB,
then transcribed with the model the server had. Voice isolation and video
generation have met only a fake server in the test suite (no isolation
model could be fetched; video models were not downloaded).
