# oxinfer servers

[oxinfer](https://github.com/KarpelesLab/oxinfer) is a local inference
server: the OpenAI API, and besides chat image generation, speech,
transcription, embeddings, OCR, depth, voice isolation, video — and a
cluster of machines sharing their models. atelier is a client of all of
it.

Any provider can be an oxinfer server: a `[[provider]]` of `atelier.toml`,
the `env` endpoint (`ATELIER_BASE_URL`), or the server [`--local`](local.md)
runs. atelier recognizes one by asking it once, at startup:
`GET /api/web/info` answers `{"oxinfer": true, …}` (a server that is not
oxinfer answers 404, or nothing, and is left alone). When several
providers are, `[oxinfer] provider` names the one to use:

```toml
[[provider]]
name = "ox"
base_url = "http://192.168.0.25:10000/v1"
api_key_env = "OXINFER_KEY"

[oxinfer]
provider = "ox"          # default: the first provider that is one
image = "kromoss-dmd2"   # a model per kind; unset: the server's best of that kind
```

Requests carry the provider's key (`Authorization: Bearer`). What the key
may do is the server's call: an **admin** key manages the server (loads,
unloads, downloads, cancels); a **user** key runs the models and reads
their state.

`--local` uses such a server rather than start one, and an oxinfer of
yours already running on the machine too (see
[An oxinfer that is already running](local.md#an-oxinfer-that-is-already-running)).

## The tools' models

```toml
[oxinfer]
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

## Cluster and models

`/oxinfer` shows the server and its cluster; with an admin key it manages
the cluster's models.

| Command | |
|---|---|
| `/oxinfer`, `/oxinfer status` | The server (version, host, provider, the key's role), its health (`/health`: degraded, warnings), whether a newer oxinfer is out; the cluster's totals (members up and down, memory, VRAM, tokens/s, requests); per member its state, version, device and backend, memory budget and what is free for models, VRAM, load (tokens/s now and at best, requests, forwarded), the models loaded there, and a pending self-update; the downloads of every member with their progress; the requests in flight |
| `/oxinfer models [kind]` | Every model the cluster has — loaded, being loaded, or only on a member's disk — with its kind, where it is, and the size of its files (`GET /v1/cluster/models`). `kind`: `chat`, `image`, `speech`, `transcription`, `embedding`, `ocr`, … |
| `/oxinfer catalog [kind]` | The models oxinfer can fetch (`GET /api/web/catalog`), by kind, smallest download first: parameters, download size, whether it is on this server's disk, the speed expected on this hardware, the number of variants; then the presets |
| `/oxinfer requests` | The requests in flight: id, kind, model, stage (queued, downloading, loading, prompt, generating), elapsed time, progress, client |
| `/oxinfer load <model> [member]` | Load a model where the cluster would put it, or on the member named (its name, the start of its id, or `self`); the load is followed until the model is ready |
| `/oxinfer unload <model>` | Unload it on every member that has it loaded or loading |
| `/oxinfer download <model> [member]` | Fetch a model's files; followed until done, with a line at every tenth |
| `/oxinfer cancel <id>` | Cancel a request in flight (`req-N`, a video job) or a running download (`dl-N`, or its model) |

**Downloads are asked first.** A download of a gigabyte or more — the
server's own plan says how much is missing — starts only on your yes, as
`/local` asks: *Download Qwen/Qwen3-235B-A22B (470.2 GB)?* So does a load
that would download the model first. Where nobody can answer (a headless
run), the answer is no. A download that has started goes on if atelier
stops following it; `/oxinfer status` shows it, `/oxinfer cancel` stops it.

**Admin only.** Load, unload, download and cancel need an admin key. With a
user key they say so (*this needs an admin key: the key of provider 'ox' is
a user key…*), and a server that listens beyond its machine without any
key takes no change from anyone (*read-only*), which is said too.

From a shell, `atelier oxinfer` shows the same, read only, for scripts:

```sh
atelier oxinfer                  # status
atelier oxinfer models chat
atelier oxinfer catalog image
atelier oxinfer requests
atelier oxinfer status --json    # the data, as the serve protocol's oxinfer/status answers it
```

It finds the server among the providers a session in the current
directory would have (the project's `atelier.toml` once trusted, the
user's, `ATELIER_BASE_URL`). The server `--local` runs is a session's own
and is not among them: ask it from the session, with `/oxinfer`. The exit
status is 1 when there is no server.

Front ends get the same as data through the [serve protocol's
queries](protocol.md#oxinferstatus-oxinfermodels-oxinfercatalog):
`oxinfer/status`, `oxinfer/models` and `oxinfer/catalog`, which pass
oxinfer's own answers on.

## Progress

oxinfer says what it is doing before the first token of a streamed chat:
that it is downloading the model, loading it, waiting for it (another
request has it), reading a long prompt. When the main model's provider is
an oxinfer server, atelier asks for these as events
(`"stream_options": {"progress": true}`, an oxinfer extension) and shows
them instead of a silent wait:

- **The terminal interface** shows each in the status strip, in place of
  *working*: `⠋ downloading qwen: model.safetensors 42% (735 MB of 1.8 GB) 12s`,
  `⠋ reading the prompt: 512 of 1219 tokens 30s`. It is gone once the
  answer starts.
- **The line interface and `--print`** print a line now and then (dim;
  on standard error with `--print`, an `info` event in `stream-json`): at
  each new stage or file, every quarter of a download or a prompt, and
  every 20 seconds otherwise.
- **The serve protocol** sends every one as
  [`event/progress`](protocol.md#notifications-atelier--client), with the
  server's fields (`stage`, `model`, `file`, `index`, `count`, `done`,
  `total`) and the line (`text`).

The extension is only sent to a provider known to be oxinfer (found so at
startup, or the `--local` server once it is used); every other provider
gets exactly the request it always got.

When `--local` (or `/local`) starts its server during a session, the
oxinfer tools that a server found at startup would have brought are added
then.

## Images and vision

| Tool | What it does | Writes |
|------|--------------|--------|
| `image_generate` | a prompt to PNG images (`size`, `n`, `seed`, `steps`, `guidance`, `negative_prompt`) | the PNGs (default `images/<words of the prompt>.png`, numbered past existing files) |
| `image_edit` | images of the project and a prompt (with a `mask`, a `strength`) to a PNG | `<name>-edited.png` beside the first image |
| `ocr` | the text of an image: plain, Markdown or JSON (lines, boxes, confidences) | nothing |
| `depth` | metric depth of an image (a color map, and the focal length, fields of view and depth range), or of a video (its depth preview) | `<name>-depth.png` / `.mp4` beside the input |

Their parameters are in [Built-in tools](tools.md#oxinfer-images-and-vision).

```toml
[oxinfer]
image = "kromoss-dmd2"               # a model id, repository or catalog preset
ocr = "llamaindex/OCRia-nano-1"
depth = "apple/DepthPro2-S"
```

**What the agent sees.** A picture a tool made comes back twice: its path
and size, and the image itself, so a model that takes images looks at what
it made (as `read` shows one, up to 3.75 MB: a 1024x1024 PNG fits). A model
that does not take images gets the path.

**Images.** `POST /v1/images/generations` (JSON) and `/v1/images/edits`
(multipart: `image`, or `image[]` for several, and `mask`), answered as
`b64_json`. Generation is slow next to the other tools — loading an image
model takes tens of seconds to minutes, and a step of a large one can take
seconds (13 s at 512x512 for Kromoss on the machine below) — so a call
waits up to an hour (three when the model is
downloaded first). The server's per-step progress (`stream: true`) is not
used: a tool call has no way to show it yet. Catalog presets (`kromoss-dmd2`,
a LoRA over `lodestones/Kromoss`) are named like models; the approval prompt
counts a preset's own files and its base when that is not cached.

**OCR.** `POST /v1/ocr` with the image as `file`; `format` is its
`response_format`. `markdown` needs the model loaded with its layout network
(`layoutnet=1`), and the server says so otherwise. PDFs are not rendered:
`read` gives a PDF's text, and a scanned page is an image to OCR.

**Depth.** `POST /v1/images/depth` with `response_format: json`: the color
map (`png`) is written, and the figures said (`focal length 273 px
(estimated), field of view 92.8° x 18.7°, depth 1.66 m to 1.73 m (5th to
95th percentile)`). A video goes to `/v1/videos/depth` as `mp4`, the color
preview of every frame.

**Models a request cannot fetch.** oxinfer fetches most models on their
first request, but some only once it lists them (OCRia-nano's ONNX files:
"is not listed, and cannot be fetched"). With an admin key, such a call —
approved for its download — has the server list the model
(`POST /api/web/models/load`) and asks again.

Tried against oxinfer 0.0.27 and 0.0.28 on a CUDA machine, 2026-12-01:
`lodestones/Kromoss` drew a 512x512 lighthouse in 8 steps in 114-129 s
(about 13 s a step there), OCRia-nano-1 read a two-line invoice back word
for word, and DepthPro2-S mapped it in 0.4 s once loaded; `atelier -p` with
`Qwen/Qwen3-8B-GGUF:Q4_K_M` asked for a sailboat and got `boat.png` in
134 s. Asked to name models the server did not have, it was refused each
download with the prompt saying so. `image_edit` has met only a fake server
in the test suite (the server's one image model, Kromoss, draws from text
only).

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
