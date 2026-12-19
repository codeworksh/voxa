# Voxa

A macOS dictation app built with Rust, GPUI, Parakeet and Whisper. Tested on Apple Silicon.

## Run

Install Rust, Xcode 26 with the macOS 26 SDK, and CMake. The build also looks for CMake in `.tools/cmake/data/bin` if installed with `python3 -m pip install --target .tools cmake`.

```sh
VOXA_SIGNING_IDENTITY=- ./build.sh --locked
open target/debug/Voxa.app
```

Use the app bundle so macOS sees the microphone usage description. The command above builds locally without a certificate. For certificate signing, omit the override, run `security find-identity -v -p codesigning` and save the 40-character hash of your chosen certificate in `.voxa-signing-identity`. The build only uses this project-local choice or an explicit `VOXA_SIGNING_IDENTITY` override. Keep the same signing identity across rebuilds. If signing fails, the last app stays intact. Ad hoc builds tie permissions to a specific binary and can leave a stale Accessibility switch after a rebuild. If Voxa says “Manual copy” while System Settings shows Voxa as enabled, click **Settings → Already on? Show Voxa in Finder and open Accessibility**, remove only Voxa from Privacy & Security → Accessibility, add the current app bundle again, then quit and reopen Voxa. Confirm both rows say Enabled.

Each bundle is thin for one architecture and contains the desktop executable at `Contents/MacOS/voxa`, the speech worker at `Contents/Helpers/voxa-speech`, and the Core ML cleanup model under `Contents/Resources/cleanup-v3`. Build the Intel bundle on an Apple Silicon Mac with the installed `x86_64-apple-darwin` Rust target and the same macOS SDK:

```sh
VOXA_SIGNING_IDENTITY=- ./build.sh --locked
VOXA_SIGNING_IDENTITY=- ./build.sh --locked --target x86_64-apple-darwin
python3 tests/packaging.py target/debug/Voxa.app --smoke-tagger
python3 tests/packaging.py target/x86_64-apple-darwin/debug/Voxa.app
```

`build.sh` requires matching app, worker and client crate versions, builds the worker with `parakeet-metal` and `whisper-metal`, verifies both executables contain only the requested architecture slice, and signs the nested worker before the bundle. `tests/packaging.py` copies the bundle to a temporary clean-install location, checks the plist, architecture slices, system-only dynamic dependencies and code signature, then launches the app and worker version commands and completes a real worker protocol handshake. `--smoke-tagger` additionally runs the bundled cleanup model. On an Apple Silicon host the Intel bundle is launched through Rosetta; launching the Intel bundle on physical Intel hardware is not yet verified.

1. Enable Microphone in Settings. Enable Accessibility if you want automatic paste.
2. Place the cursor in a blank TextEdit document. Hold Fn (Globe) until Listening appears, speak, then release. The first use may take longer while Metal prepares its kernels.
3. Press Esc during recording to cancel. Control + Shift + V pastes the last completed dictation again. The Voxa menu also has Copy last dictation.
4. Close the dashboard to keep Voxa running. Use the Voxa status item near the clock or click the Dock icon to return. When Voxa is active, the application menu next to the Apple logo includes Settings (Command + comma) and Quit (Command + Q). The View menu switches between dashboard sections with Command + 1 through 9 and Command + 0.

### GPUI dashboard prototype on macOS

Run `cargo run --locked -p voxa-gpui-prototype` to open a separate native window. Press Command-W to close it, click its Dock icon to reopen it and press Command-Q to quit. One synthetic child stays alive across window changes and exits on quit. The prototype uses no microphone, models or speech IPC; recording state from the shared core snapshot bridge drives its non-activating overlay indicator, and display-only preview updates appear in that overlay when a service feeds them through the workflow. Central visual tokens in `crates/voxa-gpui-prototype/src/theme.rs` define typography, spacing, radii, layout measurements and light/dark palettes; views follow the system appearance, including vibrant variants, and update when the OS appearance changes. Reusable form controls live in `crates/voxa-gpui-prototype/src/controls.rs`, with the interactive demo in `src/demo.rs`. The default build still launches the dictation app.

Click a sidebar entry or use Command-1 through Command-9, Command-0 for Output, Command-J for Meetings, Command-comma for Settings or Command-Shift-C for Components. Recording and Settings have sample switches. Use Tab or Shift-Tab to change focus and Space to toggle. Switching sections retains each draft and restores focus. Closing the window discards the drafts. These controls have no effect on actual preferences or playback. The Components section is an interactive gallery of reusable buttons, text fields, toggles, selectors and validation messages in disabled, focused, invalid, busy and open states. The other sections are navigation previews.

The Home panel shows the live application-core status and buttons for recording, live transcription, model selection and loading, and idle unload. Typed GPUI actions dispatch to an application state owner running on a background thread, which publishes snapshots back to every open window. Reopening the window restores the current core state; closing one window drops only its subscription. The prototype still uses no microphone, model files or speech IPC.

## Daily use

| Shortcut | Action |
| --- | --- |
| Fn (Globe) | Hold to talk and release to paste |
| Control + Shift + Return | Press once to start hands-free recording and again to finish |
| Esc | Cancel |
| Control + Shift + V | Paste the last completed dictation again |

In the default Hold mode, tap Fn briefly or use it with another key to skip dictation. Voxa waits 120 ms before starting. If Fn opens emoji or switches languages, set “Press 🌐 key to” to “Do Nothing” in System Settings → Keyboard. Use a keyboard that exposes Fn to macOS. Both modes can continue beyond three minutes. Stop to deliver the complete text once, or press Esc to discard the entire dictation. Open **Voxa → Settings** from the menu bar.

- **Home** shows the shortcut, live status, microphone, activity totals and searchable dictations grouped by date. Click Copy beside a saved entry or Copy last dictation for the current replay. Use **Shortcuts** for recording, cancellation and replay keys.
- **Settings** (Command + comma) lets you select an input for the next recording. Refresh after connecting a microphone or choose System default to follow macOS. Sound cues and launch at login are off by default. Login registration requires macOS 13 or later and may require approval in System Settings.
- **Models** (Command + 6) offers Parakeet Unified English, Whisper Base and Whisper Small. Verify & Reload checks local copies and downloads the pinned model if necessary. Install in Voxa copies a verified Hex model if available. Removing Voxa’s copy also disables automatic loading until you choose Verify & Reload or Install in Voxa.
- **Dictionary** and **Snippets** accept one rule per line. Save changes applies only the current editor. Enter `Voxa` to normalize capitalization or `voice app => Voxa` to replace a whole phrase. Matches ignore case and prefer the longest match at each position. Replacements run once. A snippet like `my sign off => Best,\nAlex` expands when spoken alone, ignoring trailing sentence punctuation. Snippets take priority over dictionary rules.
- **Insights** counts completed dictations, final words and recording time locally, including manual-copy results. Replay and cancellation do not add counts. Reset statistics clears the totals. History is off by default. When enabled it saves final text, timestamps, model, language and timing locally in plain text in Voxa’s macOS preferences. The default limit is 50 entries. Detected protected inputs skip activity tracking. Turning history off stops new entries. Clear history in Settings removes saved entries and leaves the current replay in memory. Use the Copy button beside any transcript.

## Models and history

Open **Models** (Command + 6) to select a speech model. Voxa verifies file sizes and SHA-256 checksums for catalog models. Switching releases the previous speech session and keeps installed files. Models are stored in `~/Library/Application Support/Voxa/models`. Removing a Voxa copy leaves any Hex copy in place.

| Model | Download | Dictation |
| --- | ---: | --- |
| Parakeet Unified English | 731 MB | Default English streaming model with partial previews |
| Whisper Base | 148 MB | Multilingual, transcribes after release |
| Whisper Small | 488 MB | Larger multilingual option, transcribes after release |

With Whisper, choose **Detect language** or select a language hint. Accuracy varies by language, recording and model. English goes through the usual cleanup path. Non-English dictation skips English cleanup, commands and workflows. Manual dictionary rules and snippets remain available.

In **Models → Speech model → Import GGUF…**, choose a trusted local 16 kHz Parakeet or Whisper speech model compatible with transcribe.cpp. Voxa checks the GGUF directory, architecture and tensor bounds before opening the model. This checks compatibility and does not authenticate the file. One external entry is saved by path. Keep it in place for restart and idle reload. **Replace GGUF** changes the reference and **Forget GGUF** removes it. Neither modifies the original. Choose a built-in model to resume after forgetting.

Dictation supplies up to 64 unique saved spellings (up to 64 UTF-16 units each) from Dictionary and learned corrections to decoders with vocabulary support. Parakeet previews remain provisional. A final pass on each segment applies vocabulary hints and can add latency. Unsupported decoders retain text corrections.

**Clean** mode formats supported non-English dictation locally. Literal mode, mixed or unknown languages and unsupported languages keep the original formatting. Examples follow.

| Language | Recognized | Clean |
|---|---|---|
| Spanish | cómo estás | ¿Cómo estás? |
| French | bonjour ,mon ami ! | Bonjour, mon ami ! |
| German | wie geht es dir | Wie geht es dir? |
| Hindi | नमस्ते दुनिया. | नमस्ते दुनिया। |

**Unload now** releases the speech model from memory while keeping the lightweight cleanup model available. The default keeps speech loaded. Choose 1, 5 or 15 idle minutes for automatic unloading. The next dictation or import rechecks and loads the local weights. If files are missing, use **Verify & Reload**.

**Transcribe file** processes local audio supported by macOS, including WAV, AIFF, M4A and MP3. The importer converts to mono 16 kHz in memory and divides long files near pauses. English imports use Hex and Clean formatting. Review and copy the raw or final result in the results window. Imports use the speech worker until completion or cancellation, which takes effect at a segment boundary. They follow history settings, skip automatic paste and leave dictation statistics and replay unchanged.

In **Settings**, turn on **Save transcripts locally** to keep history. **Include raw speech text** separately saves the speech model output before Voxa cleanup. Both settings default off and affect new entries. Under **Home**, search either version and choose **Compare** or **Details**. You can retain the latest 10, 50, 100 or 250 entries with an optional 1, 7, 30 or 90 day limit. Both limits apply. Expiry runs on launch, while open and when saving. Turning history off keeps existing entries until expiry or manual clearing.

**Insights** reports average finalization and cleanup times for timed dictations, including those with history off. Finalization measures from stopping capture to receiving the transcript, excluding streaming work already completed while speaking. Cleanup ends before clipboard delivery. Individual times appear in saved entries. Reset statistics also resets timing aggregates.

### Optional migration on macOS

The legacy desktop still uses macOS preferences. To prepare the version 1 storage files for the migration, quit Voxa first. From the checkout with Python 3.9 or later, run one of these commands.

```sh
python3 tools/migrate.py migrate
python3 tools/migrate.py rollback
```

Migration exports the `sh.codework.voxa` domain locally and stops if the domain is empty. Under `~/Library/Application Support/Voxa`, it writes `settings/preferences-v1.plist`, `settings/models-v1.plist` and `history/entries-v1.plist`. Catalog models stay in `models`. An external GGUF keeps its original path. No model files are opened or moved. The history import applies the existing age and count limits. The original domain stays untouched.

The unencrypted `history/legacy-<SHA256>.plist` backup contains the complete exported domain, including any original raw and expired history. Keep these files private. Clearing legacy history does not erase the export, migrated data or backup. Rollback removes the unchanged migrated files, leaving the original domain and backup intact. Delete retained backups yourself only after rollback if you no longer need them.

Only a `committed` version 1 `settings/migration.plist` marks ready data. Repeat the same command after interruption. An unchanged migration is a no-op. Changed source data requires rollback before a fresh import. Modified destination files, corrupt records and damaged backups block automatic replacement. Resolve conflicts manually before retrying. Run `python3 tests/migration.py` to exercise migration with disposable fixtures.

## Recording and delivery

Open **Recording** (Command + 8) and choose **Test input**. Allow microphone access if prompted and repeat the check. Speak the sample phrase for five seconds. The meter checks for silence, very quiet input and clipping. Only levels are measured. Closing the dashboard or leaving Recording stops the check. Choose a different microphone in Settings. Permission check also shows when Accessibility is missing and links to the current build in Finder.

- **Live transcription** shows the latest provisional words above the recording indicator. Short utterances can finish before the first partial result. Only the final text is delivered. Detected protected fields suppress previews and automatic paste, and never place transcript text on the clipboard. Changed, protected or unverifiable targets suppress previews and fail closed for automatic insertion; the host offers an explicit manual copy fallback instead.
- **Playback during dictation** keeps the current volume by default. Choose 50% or 25% of the starting output level, or mute the Mac’s default output. This affects all apps playing through that device. Leave the separate pause option off to keep Music and TV playing. Microphone gain, meetings and mic tests are unaffected. When dictation ends, including cancellation or an audio error, Voxa restores the original device only if it is still connected and its adjusted control is unchanged. Unsupported outputs such as fixed-volume displays may ignore the setting.
- **Pause Music and TV during dictation** is off by default. Enable it in Recording and allow macOS Automation access for each running player when prompted. You can review access under System Settings → Privacy & Security → Automation. Voxa checks playback asynchronously, so the first moments of audio may still be captured. It resumes only a track it paused that is still paused at the same position when dictation stops, including Esc and recording errors. A seek, track change, player quit or unavailable playback information can leave playback paused. Browser tabs and other players are unsupported. Meetings and microphone checks do not control playback.
- **Keep microphone warm** is off by default. On devices with timestamped buffers it keeps the input open for five seconds after capture and discards idle audio. The macOS microphone indicator stays on during that time.
- **Smart spacing** starts enabled. **Live transcription** is off by default. In Clean mode, spacing reads at most one character on either side of an empty selection using Accessibility. Unsupported fields, selections and technical inputs keep the original spacing.
- **Copy only** leaves the result on the clipboard without sending a paste event. Replay also copies. The previous clipboard is replaced. Ordinary copy-only dictation works without Accessibility. Selection editing still needs access.
- Releasing Hold or finishing hands-free captures at least 80 ms more audio and waits for 120 ms of quiet, with a 440 ms deadline checked every 50 ms. Esc cancels immediately. Quiet audio receives bounded gain without changing system volume.

Open **Shortcuts** (Command + 5) to change the primary shortcut, hands-free toggle and replay. Pick Fn or a listed modifier combination and a letter, Space or Return. Choose Hold, Tap or Double-tap and click **Save shortcuts**. Tap and double-tap toggle recording on and off. Double-tap within 380 ms. Esc remains fixed. **Use defaults** restores the table above.

## Intelligent dictation

Open **Dictation** (Command + 7). Choose the default mode or pick a running application and set an override. Choose **Use default** to remove an override. Voxa uses the app active when recording starts. Reopen the page to refresh the app list.

- **Clean** is the default. It removes common hesitations such as “um”, “uh” and “erm”. Say “Meet Monday, I mean Tuesday” for “Meet Tuesday”, or “Send it, scratch that, save it” to restart. Single-word repairs rely on punctuation or an explicit “no, I mean” cue. Check results before sending.
- **Developer** adds vocabulary such as “git hub” → GitHub, “type script” → TypeScript and “C plus plus” → C++. All modes except Literal format lists that start with “first … second …” or “bullet point … next item …”.
- **Literal** skips cleanup, learning, learned spellings and commands. Your manual dictionary and snippets still apply. Exact snippets run first in all modes. For equal phrase matches the manual dictionary takes precedence over learned spellings, followed by developer vocabulary.

**Hex CleanupTagger v3.1** runs locally by default on English prose in all modes except Literal. Voxa applies explicit spoken rules, then uses the tagger for contextual corrections, punctuation and capitalization. The Models page shows readiness. If loading or prediction fails, the transcript continues through the remaining steps. Use Verify & Reload to retry. Literal text, snippets, selected-text edits, formatted lists and recognized command lines bypass automatic prose formatting.

The build verifies a local copy of the [macOS model](https://github.com/anomalyco/hex/releases/tag/model-cleanup-tagger-3) from Hex or the build cache. If needed, it downloads the pinned 30 MB archive and verifies its SHA-256. Xcode compiles the model into the app with its tokenizer, runtime settings and license notices. The bundled tagger runs offline without Hex installed. See `licenses/` for attribution.

The optional **Apple Intelligence** step uses Apple Foundation Models on supported Macs with Apple Intelligence available. It handles punctuation and capitalization in Clean mode for single-line transcripts up to 500 UTF-16 units. If the model is unavailable, takes more than four seconds, or changes the words, Voxa keeps the previous result. No cloud service is used.

Final rules normalize punctuation spacing, capitalize sentences and the pronoun “I”, add commas after common responses, recognize direct questions and add missing periods to prose. Existing punctuation and standalone addresses are preserved. These rules run even when Apple Intelligence is off.

Turn on **Voice commands** to use these in all modes except Literal. Apple Intelligence and voice commands are off by default. Existing preferences are preserved.

| Say | Result |
| --- | --- |
| “Voxa, learn Sarah as S A R A” | Save Sarah → Sara for future dictations. Repeat with a new spelling to update it. |
| “Voxa, uppercase” or “Voxa, lowercase” | Change the case of selected text. |
| “Voxa, title case” | Capitalize the words in the selection. |
| “Voxa, replace Monday with Friday” | Replace every case-insensitive occurrence inside the selection. |

Select the text before recording. Editing requires Accessibility and an app that exposes both the selection and its range. Voxa checks the range at recording start and checks the selected text again before pasting. Selection edits use the clipboard and stay out of history, statistics and replay. Spoken spelling rules are stored in local preferences even with history off. Review or forget them under **Dictation → Learned spellings**. Automatic learning is separate and off by default.

## Advanced intelligence

Open **Intelligence** (Command + 9). In all modes except Literal, spoken formatting and sound-alike matching for saved vocabulary are on by default. Use Literal mode to keep spoken instructions as words. The local Hex decoder combines deletion safeguards, casing, punctuation and formatting for numbers, units, time, addresses and code. The following examples show supported English phrases. Recognition and formatting depend on context.

| Say | Result |
| --- | --- |
| “hello comma how are you question mark” | Hello, how are you? |
| “new line” or “new paragraph” between phrases | One or two line breaks |
| “open quote” and “close quote” around words | Quoted text |
| “user underscore name” | `user_name` |
| “forty two dollars and fifty cents” | $42.50 |
| “five hundred rupees” | ₹500 |
| “March twenty first twenty twenty six” | March 21, 2026 |

Three optional features use macOS Accessibility in compatible editors. All start off and skip Literal mode, Copy only and detected secure fields. The editor context is processed locally.

- **Visible identifiers** uses the focused window title and up to 4,096 UTF-16 units of visible field text to recognize up to 64 names such as `useState` in Developer mode. These hints are temporary.
- **Surrounding text** checks up to 96 UTF-16 units on each side of the caret in Clean mode. It can lowercase a connecting word and drop an extra period when pasting mid-sentence.
- **Learn spelling changes** checks a verified paste of up to 512 UTF-16 units for up to 12 seconds. A stable, closely related one-word change can save a spelling pair even when history is off. Focus changes and new recordings stop the check. Review or remove mistakes under **Intelligence → Learned spellings**.

Enable **Voice commands** in Dictation (Command + 7), select text and say “Voxa” followed by an edit. Try “bullet list”, “numbered list”, “remove bullets”, “snake case”, “camel case”, “kebab case”, “sentence case”, “wrap in quotes”, “wrap in parentheses”, “wrap in backticks”, “fix punctuation”, “clean up”, “insert urgent before request”, “append today”, “prepend please” or “remove word really”.

## Personalized output

Open **Output** (Command + 0) to test a mode, create a workflow or set a website override. **Dictation** (Command + 7) sets the default and per-app choices. Existing choices are preserved.

| Mode | Example behavior |
| --- | --- |
| Casual | “See you soon.” becomes “See you soon”. Questions keep their question mark. |
| Professional | “Hey, I’m ready” becomes “Hello, I am ready.” Common contractions expand. |
| Notes | “Buy tea next item call Jo” becomes two bullets. Existing formatted lists are preserved. |
| Prompt | “Could you draft an email context project launch constraints ten words” becomes a direct request with separate Context and Constraints lines. Voxa formats the prompt without answering it. |

These four styles use local rules and work without Apple Intelligence. They apply to new dictations. Exact snippets and voice edits bypass the style.

**Workflows** combine a base mode, optional on-device Apple Intelligence instructions, phrase replacements and a template. Give the workflow a name and pick a base mode other than Literal. For a status update, try the instruction “Keep it concise and use first person”, a rule such as `design team => Product Design`, and a template containing `Weekly update` followed by `{text}` on the next line. Include the placeholder exactly once. Save, then try it under **Test output**. Choose the saved workflow in Dictation or Websites to use it for recording.

Open **Output → Workflows → Steps** to change the order with the arrows or uncheck a step. Choose **Done**, then **Save**. Each app or website uses the order saved with its selected workflow. Older workflows keep the original order of Apple Intelligence, dictionary, workflow replacements, base style and template. For example, move Template above Replacements to apply the rules to the template text too. Test output uses the same saved order as dictation. Speech recognition, cleanup, exact snippets, voice edits, protected-field checks and delivery are outside the list.

Adding instructions explicitly enables rewriting for that workflow, independently of the Clean punctuation switch. By default this runs after Hex and before dictionary replacements, style and template. Instructions are limited to 600 UTF-16 units and text to 1,000. If the model is unavailable, times out after six seconds, encounters protected technical characters or changes numeric tokens, Voxa keeps the pre-rewrite text and continues the remaining steps. AI can still change meaning. Review important text. Workflow settings are stored locally even when history is off.

### TypeScript transforms

In **Output → Workflows → TypeScript**, enter a synchronous function named `transform`. It receives the current step’s text as one string and must return a nonblank string. Use erasable TypeScript annotations. Imports, exports, package dependencies, promises, JSX and TypeScript syntax requiring code generation are unsupported. Voxa strips types without type checking.

```ts
function transform(text: string): string {
  return text.replaceAll("Voxa", "VOXA")
}
```

Enable the script for this workflow, choose **Apply**, then **Save**. Try it with **Test output** before assigning the workflow to an app or website. The step defaults to last. Use **Steps** to move it or temporarily skip it. Scripts are stored locally with the workflow even when transcript history is off. Existing workflows run no scripts unless you enable one.

Use only trusted code. Each run starts a fresh Node.js 26+ process from `/opt/homebrew/bin/node` or `/usr/local/bin/node`, with an empty environment and no file, network, native add-on or subprocess grants. Voxa sends the source and text over a pipe. The script receives no editor, clipboard or history API. These limits do not make untrusted code safe. No model or package is downloaded.

The source limit is 8 KiB and input and output are each limited to 64 KiB of UTF-8. Script execution has a 150 ms limit, the process has a 1.5 second deadline and V8 old space is limited to 48 MiB. If the runtime is unavailable, the script times out, throws or returns invalid output, the next step receives the unchanged input. Test output reports the fallback.

Run `cargo test --locked typescript_ -- --ignored` with Node 26+ installed to exercise the runtime and ordered workflow together.

### Website rules

**Websites** matches an exact hostname such as `docs.example.com`. Website rules take priority over app rules, followed by the default. Saving the first rule enables Accessibility address checks for supported browsers including Safari, Chrome, Firefox, Edge, Brave and Arc. Voxa uses the window document or a parent web area's URL. Only the hostname is kept. If the browser does not expose an address, or Copy only is enabled, the app or default choice applies. Removing all rules disables address checks.

**Test output** runs a typed sample through the selected saved settings, including snippets and the dictionary. It skips editor context, voice commands and delivery. Samples stay out of history, statistics and replay.

## Meetings and integrations

Open **Meetings** (Command + J) to record with the input selected in Settings, or **Open audio** to process an existing recording. Get permission from participants first. Starting a meeting reserves the speech worker. Wait for **Recording** before speaking. The menu bar displays **● Voxa REC** during recording. Closing the dashboard keeps recording. Choose **Stop meeting** in the dashboard or menu bar to finalize. Regular dictation resumes when processing finishes.

- **Include Mac audio this time** mixes audio from other apps with the microphone for that meeting. Headphones help avoid echo. macOS may request Screen & System Audio Recording access. Voxa subscribes only to audio. If capture fails, the status shows that only the microphone is available. The checkbox resets after the meeting.
- **Label up to 4 speakers** uses [Sortformer v2.1 Q8_0](https://huggingface.co/handy-computer/diar_streaming_sortformer_4spk-v2.1-gguf/tree/60ebab3ef7cae9869be0abcde13360347e96ba03) locally. The first use may download 139 MB of verified weights. Speaker numbers follow first appearance and reset each meeting. The estimates can be wrong for overlapping speech or short turns. Use **Name speakers** to label voices in the current notes and exports. Voxa does not maintain voice profiles.
- **Summary** extracts representative transcript passages, with English cues for decisions and follow-ups. Review the timestamped transcript for context. Recognition and labeling run in chunks, so text may take several seconds to appear. Live audio buffers stay in memory.
- **Copy notes** or **Save as** exports the summary and transcript. Completed meetings follow the transcript history setting. When enabled, the copy in history contains the original speaker labels. Later renames apply to the open notes and subsequent exports. **Clear** clears the working view. Manage history separately in Settings.

### CLI

The same app executable supports headless commands. Use **Meetings → Integrations & updates** to copy the executable command. Output is JSON. Use a dash to read text from standard input. Choose an installed speech model with the optional argument `parakeet`, `base` or `small`, followed by `auto` or a two-letter language hint. Set up models in Voxa first. Headless commands read verified weights without downloading anything, saving history or opening the microphone.

```sh
VOXA="$PWD/target/debug/Voxa.app/Contents/MacOS/voxa"
"$VOXA" --help
"$VOXA" cleanup "are we ready question mark"
printf '%s' "We agreed to ship Monday. I will send the agenda." | "$VOXA" summarize -
"$VOXA" transcribe recording.m4a base es
"$VOXA" meeting meeting.wav parakeet en
```

### Local HTTP API

Start the server explicitly in Terminal. It uses a private Unix socket at `~/.voxa/api.sock` (0600) in a 0700 directory. It opens no network port. Stop with Control + C. Each connection handles one request, with a 1 MiB JSON body limit. Clients running as the same Mac user can access the socket. Omit `--audio-dir` for text-only access. Choose a dedicated audio folder and share only recordings you want clients to access.

```sh
"$VOXA" serve --audio-dir "$HOME/Music/Meetings"
```

In another terminal run

```sh
curl --unix-socket "$HOME/.voxa/api.sock" http://localhost/v1/health
curl --unix-socket "$HOME/.voxa/api.sock" -H 'Content-Type: application/json' \
  -d '{"text":"We decided to wait."}' http://localhost/v1/summarize
curl --unix-socket "$HOME/.voxa/api.sock" -H 'Content-Type: application/json' \
  -d '{"file":"sync.wav","model":"base","language":"auto","speakers":true}' http://localhost/v1/meeting
```

POST `/v1/cleanup` and `/v1/summarize` take `text`. POST `/v1/transcribe` and `/v1/meeting` take `file`, optional `model` and `language`. Meeting requests also accept `speakers` (default true). Meeting results contain `seconds`, a `summary` and `turns` with `start_ms`, `speaker` and `text`.

### MCP

Choose **Copy MCP config** for a JSON configuration with the absolute executable path. Add it to your chosen MCP client. The stdio server uses newline-delimited JSON-RPC and supports initialization, ping, tool discovery and tool calls. Default tools are `cleanup` and `summarize`. For `transcribe` and `meeting`, change the argument array to `["mcp", "--audio-dir", "/absolute/path/to/shared/audio"]`. The client receives tool results and may send them elsewhere according to its own settings. Voxa exposes no history, microphone, clipboard or settings tools.

### Local automatic updates

This private build has no release feed. Running `VOXA_SIGNING_IDENTITY=- ./build.sh --locked` verifies and replaces the local bundle. Turn on **Automatically restart for newer local builds** to detect a higher build number at that same path every 30 seconds while hidden and idle. Voxa checks the bundle identifier, executable name and code signature integrity before relaunching. An ad hoc signature does not establish publisher identity. Only use this in a trusted local build directory. Open meeting notes block relaunch. Save and clear them first. Replay and unsaved drafts are lost on restart. **Check & restart if newer** runs the check immediately.

## Implementation

See the [architecture and crate dependency rules](docs/architecture.md) for the planned split between the desktop app and speech worker. The notes below describe the current macOS app.

- `crates/voxa-core/src/state.rs` defines the shared, platform-independent `AppState` for the dictation state machine, worker readiness, model selection and typed errors. Each session moves from idle through recording, finalization, inference and delivery, or terminates by cancellation or a typed failure. It allocates nonreusable session IDs, rejects invalid or duplicate transitions and stale updates, and validates phase changes without GPUI or platform services. `crates/voxa-core/src/trigger.rs` routes press, release and toggle shortcut actions into the same shared command workflow with configurable Hold, Tap and Double-tap trigger modes, hold delay and double-tap window. Short pushes are ignored in Hold mode, a trigger can only stop the session it started, and the controller reports each command outcome without owning the microphone or clock.
- `crates/voxa-core/src/preview.rs`, `crates/voxa-core/src/delivery.rs`, `crates/voxa-core/src/protection.rs` and `crates/voxa-core/src/transcript.rs` implement the shared streaming preview, destination protection and final delivery workflow. Preview text is published separately from `UiSnapshot` with strictly increasing `(session, sequence)` ordering, coalescing subscriptions, redacted `Debug` output and clearing on final, cancellation, failure, new session or shutdown. `ProtectionPolicy` tracks destination state captured at recording start and rechecked before previews and final delivery. Protected targets, changed destinations and unverifiable target capabilities suppress and clear previews, block automatic delivery with a typed `Blocked` reason and explicit `Blocked::fallback` action, and never stage transcript text on the clipboard; once a protected target is observed, protection latches for the rest of that session even if focus returns to a normal field. `TranscriptWorkflow` routes commands and accepted service events through `AppState` and `accept_event_with_destination` / `observe_destination`: provisional words only update display state, an accepted `Completed` final enters a per-session delivery gate at most once or returns a redacted `BlockedDelivery` for explicit manual fallback, and only host confirmation completes delivery. Duplicate, stale and late finals or confirmations are rejected, preview text never feeds delivery, batch-only engines deliver without previews, and live preview off suppresses provisional display while still delivering the final transcript. `crates/voxa-gpui-prototype/src/preview.rs` provides a standalone GPUI `PreviewView` that awaits preview updates off the render path, while the bridge also forwards preview subscriptions to the prototype's non-activating overlay so provisional words update the indicator without recreating its window.
- `crates/voxa-core/src/recovery.rs` implements the portable failed-dictation recovery and cancellation coordinator. It retains canonical PCM through an injected `RetainedAudio` boundary, replays it into a fresh monotonic attempt after a worker failure under a bounded `RetryPolicy`, routes the single accepted final through the shared transcript and delivery gate, rejects duplicate and late attempt results, and clears retry data on success, failure, delivery, cancellation or expiry. Cancellation cancels all attempts for the session and a cancelled session cannot be revived by a worker restart. Typed outcomes, status and diagnostics contain no transcript or audio text and `Debug` output is redacted. `RecoveryAudioStore` in `voxa-audio` adapts the private temporary `RecordingRetention` store to this boundary with live replay during capture, the speech supervisor backend is exercised by the real mock-worker recovery tests, and destination protection blocks protected recovery previews/finals with retry cleanup.
- `crates/voxa-core/src/workflow.rs` defines portable output workflow ordering, toggles, literal rules, snippet precedence, vocabulary collection, AI and script fallback guards and formatting hooks shared by desktop clients.
- `crates/voxa-audio/src/lib.rs` defines the portable microphone capture boundary: backend selection for macOS Audio Queue, Windows WASAPI and Linux PipeWire/PulseAudio/ALSA, canonical 16 kHz mono PCM frames with sequence numbers and sample-clock timestamps, a nonblocking bounded queue with an explicit overflow policy and lock-free metrics for queue depth, peak depth, dropped frames and slowest callback offer, permission and hardware errors, and a deterministic test-signal backend. `crates/voxa-audio/src/devices.rs` adds passive microphone enumeration and input selection: system default or an explicit stable device identifier, refreshable provider snapshots, bounded metadata validation, saved-selection restore, and fail-closed handling when the selected device is unplugged or missing on restart. Device names and identifiers are redacted from diagnostics. `crates/voxa-audio/src/session.rs` adds main-process recording ownership: one microphone backend, unique nonreused recording IDs, one active session at a time, per-session bounded frame streams with shared overflow counters, rejection of stale stop or cancel requests, reaping of finished capture threads, and input release on stop, cancel, shutdown, drop or failed start. A normal stop lets the consumer drain buffered audio. Cancellation and shutdown invalidate queued frames. `crates/voxa-audio/src/normalize.rs` adds streaming PCM normalization from supported input channels (1–8) and sample formats (signed 16/24/32-bit or float32) at 8–192 kHz to canonical mono 16 kHz signed 16-bit frames, with exact rational resampling, duration-preserving finish, clipping reports and continuity across arbitrary byte splits. `crates/voxa-audio/src/meter.rs` adds bounded-rate live input metering and waveform publication: `InputMeter` analyzes offered frames by audio-sample time into normalized peak, RMS, clipping counts and a fixed-width waveform summary, while `MeterPublisher` keeps only the latest reading per subscriber so slow UI consumers never build a backlog or delay the capture callback. `CaptureSink::offer`, `capture_queue_with_meter` and `AudioRecorder` meter every frame before bounded queue acceptance, independently of transcription backpressure; tests cover silence, clipping, waveform bins, rate bounds, coalescing slow subscribers and recording latency while the queue is stalled. `crates/voxa-audio/src/vad.rs` adds offline voice activity detection with configurable pre-roll and end-of-speech silence: each speech boundary carries bounded pre-roll frames so word onsets are not clipped, short pauses shorter than the configured trailing silence never emit false stops, and flush closes an active phrase on stop; tests cover silence, subthreshold noise, short phrases, pauses and configurable pre-roll/end-of-speech boundaries. `crates/voxa-audio/src/retention.rs` adds bounded private temporary retention of canonical retry audio independent of the speech worker: each captured frame can be appended while streaming, sealed after capture, and replayed as the exact same ordered PCM after worker death under fresh request IDs. It uses fixed 4 KiB I/O buffers, owner-only `0700`/`0600` temporary storage on Unix (Windows inherits the per-user temporary root ACL), explicit byte/sample/duration limits that fail without truncating retry data, typed expiry cleanup after the recovery window, and byte-count inspection without reading content. Success, cancellation, expiry and drop remove the temporary file and directory, and `Debug` output redacts paths and audio samples. The legacy desktop still uses its Audio Queue bridge until the capture service migrates.
- `crates/voxa-speech-engine/src/lib.rs` defines the dependency-free speech engine and model interface: model metadata, streaming/batch/live-preview and language capabilities, load/unload lifecycle, ordered PCM streaming with provisional previews, cancellation and a batch convenience path. `MockEngine` provides deterministic streaming, multilingual batch and custom-model profiles plus configurable capability profiles for contract tests. Behind the optional `parakeet` feature, `ParakeetEngine` implements the same contract with local transcribe.cpp streaming inference for Parakeet Unified English and explicit local Parakeet GGUF paths; it checks the pinned built-in size and SHA-256, streams ordered PCM with live previews, flushes a bounded trailing silence and releases its worker thread on unload. Behind the optional `whisper` feature, `WhisperEngine` implements the same contract with local transcribe.cpp batch inference for Whisper Base, Whisper Small and explicit local GGUF paths, bounded PCM buffering, cancellation and separated finalization timing. Both native engines expose the active `ComputeBackend`, honor a `BackendPreference` of `Auto` or strict `Cpu`, select a supported Metal device through the worker-only `parakeet-metal`/`whisper-metal` feature graph, and retry on CPU if a compiled accelerator backend fails to initialize; model-file or capability failures do not trigger an unnecessary retry. Metal selection and CPU fallback never depend on GPUI or desktop rendering. The worker checks built-in weights against the desktop SHA-256 pins and checks custom files for 16 kHz compatibility. It rejects unsupported language hints before accepting PCM. Missing, incomplete or incompatible files fail locally without downloads.
- `crates/voxa-speech-protocol/src/lib.rs` defines the versioned, transport-independent speech worker wire protocol: handshake version negotiation, nonzero request IDs, canonical mono 16 kHz PCM `pcm_s16le` format, model and audio commands, acknowledgement, preview and final events, cancellation and typed terminal errors. The highest request ID is reserved as `RequestId::IDLE_UNLOAD` for worker-originated idle-timeout unload events; client allocators stop before it so idle unload never forges or collides with a client request. See [Speech IPC protocol](docs/architecture.md#speech-ipc-protocol).
- `crates/voxa-speech-client/src/lib.rs` multiplexes asynchronous speech requests over one framed connection. It matches responses by request ID, shares a monotonic ID allocator across worker restarts, isolates unknown and late replies and reports disconnects, timeouts, worker errors and shutdown as typed failures. Configurable `RequestDeadlines` enforce control, model-load and transcription budgets; a timed-out or dropped request abandons its ID and sends cooperative cancellation, while `cancel_session` cancels every tracked request for a session, including final results awaiting consumption, and releases every matching waiter. The client tracks the model last confirmed ready and any pending replacement so a supervisor can restore readiness after a restart; a reserved idle-unload event clears that readiness without disturbing newer pending loads or stale-reply protection. Audio sessions accept ordered PCM chunks or complete recordings through the same protocol, require an explicit end marker, validate increasing preview sequence numbers and accept at most one terminal response. `crates/voxa-speech-client/src/supervisor.rs` implements the core `Service` contract: it spawns one `voxa-speech` child, confirms handshake and readiness with a bounded ping, coordinates shutdown through `ApplicationLifecycle`, reaps on failed launch or stop and keeps one request ID allocator across restarts. A watchdog detects a worker that exits or stops answering pings, reaps it and restarts with bounded exponential backoff while restoring the previously ready model; repeated crashes exhaust the retry budget and leave `SupervisorStatus` in `Failed` with the last failure visible until an explicit start or `recover` resets the budget. The legacy desktop does not connect the supervisor to its in-process model worker yet.
- `crates/voxa-models/src/lib.rs` manages pinned local model artifacts for the main application: a catalog matching the legacy Parakeet, Whisper and Sortformer pins, offline verification of working copies, unique same-directory temporary staging with a bounded writer, SHA-256 verification before atomic installation, preservation of existing copies on interrupted, oversized or tampered downloads, and removal of only the application's copy. `ModelSource` separates downloads from filesystem installation with local-file and HTTPS `curl` implementations, and `ModelStore::from_paths` uses the platform models directory without creating it during resolution.
- `crates/voxa-platform/src/insertion.rs` defines native insertion sequencing for macOS, Windows, X11 and portal-backed Wayland with fail-closed destination checks, one-shot paste, conditional clipboard restoration and explicit manual copy fallback.
- `crates/voxa-speech/src/main.rs` and `crates/voxa-speech/src/lib.rs` are the separate worker binary and protocol handler. With no arguments it negotiates protocol version 1 over stdin/stdout and serves model, ping, batch and streaming audio and cancellation requests with the deterministic mock engine, including increasing `partial` previews for streaming models, typed rejection of unsupported previews or language hints, and exactly one `final` per successful session after an explicit end marker. Built with `--features parakeet`, `--engine parakeet [--model-dir PATH] [--backend auto|cpu]` serves real local Parakeet streaming inference using `parakeet-unified-en-0.6b-Q8_0.gguf` from that directory (or `VOXA_MODEL_DIR`) and explicit local paths for custom Parakeet GGUFs; it performs no downloads, opens no microphone and emits increasing `partial` previews when requested. Built with `--features whisper`, `--engine whisper [--model-dir PATH] [--backend auto|cpu]` serves real local Whisper batch inference using `ggml-base.bin`/`ggml-small.bin` from that directory (or `VOXA_MODEL_DIR`) and explicit local paths for custom GGUFs; it performs no downloads, opens no microphone and emits no partial previews. `Worker::active_backend` exposes the engine's active compute backend to embedded callers, and `--backend cpu` runs strict CPU inference without initializing an accelerator. `LoadModel.unload_after_minutes` arms an idle timer on `Worker::serve_owned` and the Whisper pipe loop; model/transcription activity resets it, health pings do not extend it, active sessions and decodes block premature unloading, and replacement or explicit unload replaces the timer. The timer releases the resident engine model and emits `model_unloaded` with `RequestId::IDLE_UNLOAD`. During decoding, the [Whisper pipe loop](crates/voxa-speech/src/whisper.rs) answers pings and cancels the matching native run without publishing a final transcript. It handles `--version` without opening the protocol, rejects other invocations cleanly, exits on parent EOF between frames and keeps diagnostics on stderr without model paths or transcripts. The desktop binary handles `--version` before integration setup or GPUI startup. The wire contract is defined separately in `crates/voxa-speech-protocol`, and `crates/voxa-speech-engine` isolates the worker-side engine boundary from protocol and desktop code.
- `src/main.rs` owns the GPUI recording indicator, session state and one model worker. The microphone supplies up to 640 samples per frame to a bounded queue. Overflow cancels delivery. Dictation splits after 20 seconds at a 300 ms pause or at 28 seconds during continuous speech. Each audio frame goes to one segment. Only the final transcript grows with the recording. A forced cut can split a word. Meetings continue until stopped.
- `src/mac.m` bridges the menu, global shortcuts, microphone permissions, 16 kHz mono Audio Queue input and paste. Voxa waits up to 1.5 seconds for modifiers to clear. With automatic paste, dictation and replay use a single Command + V event pair in every app, so browser editors receive a normal paste. It checks the destination app, window and field. Editors that expose only a window have window-level protection. Changed destinations, detected secure inputs and unverifiable targets block delivery. Automatic paste and replay mark both the temporary text and the restored clipboard as local to this Mac. Voxa preserves each readable clipboard item and its formats. Restoration waits 150 ms after the first observed read, even if that read arrives just before the four-second timeout. If no read is observed, Voxa restores after four seconds. A newer copy always takes precedence. AppKit cannot identify the reader, so a clipboard manager may trigger early restoration. Explicit Copy and Copy only use normal Universal Clipboard sharing. Apps can ignore paste events, and clipboard managers can retain text.
- `src/engine.rs` checks the SHA-256 of Parakeet Unified English Q8_0 in Voxa's model directory, then Hex's. If neither matches, it downloads the pinned 731 MB GGUF from Hugging Face into `~/Library/Application Support/Voxa/models`. Speech inference uses transcribe.cpp locally. Audio is never written to disk by the dictation path. The worker converts PCM into a reusable 1,920-sample buffer and flushes the partial batch at the end of each recording.
- `src/dashboard.h` provides the native AppKit dashboard, settings and history feed. `src/preferences.h` handles text rules, devices and local activity storage.

- `src/tagger/` handles tokenization, overlapping inference windows and decoding. `src/tagger.m` runs the compiled Core ML model.
- `src/intelligence.h` handles cleanup rules, spelling and selection checks. `src/Cleanup.swift` runs the optional model on the transcription worker and validates the response.

## Verification

### Workspace quality checks

Run `bash tests/quality.sh` from the repository root to check formatting, Clippy, dependency rules and the workspace test suite in one step. It runs the following commands, with `.tools/cmake/data/bin` added to `PATH` for the native legacy build:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
python3 tests/dependencies.py
cargo test --locked --workspace
```

`rustfmt.toml` pins formatting to the 2024 edition. Formatting works on every platform; the Clippy and workspace test commands in this script require macOS and CMake in this checkout because the root legacy desktop has native targets. On other platforms, use the shared-crate checks below.

Run `cargo test --locked -p voxa-core -p voxa-gpui-prototype` to check the core lifecycle, portable overlay placement and capability fallbacks, prototype child cleanup and, on macOS, dashboard shortcuts, pointer-free keyboard navigation, logical tab order, accessible names/roles/states, unsaved drafts, typed actions, snapshot subscriptions, non-activating indicator lifecycle, editor-focus preservation and provisional preview display (see [GPUI accessibility](docs/gpui-accessibility.md) for current screen-reader limitations). The GPUI theme tests also verify WCAG contrast ratios for both light and dark palettes, focus-ring contrast, token/size consistency across 1.0–3.0 display scales, and compact-window dashboard and overlay bounds without clipping in both appearances. Run `cargo test --locked -p voxa-core --test transcript_workflow` to exercise short and multilingual previews, reordered/duplicate/stale preview updates, batch-only final delivery, live-preview suppression, cancellation, failure and blocked-delivery paths, duplicate-final rejection, publisher clear/shutdown semantics and redacted debug output. Run `cargo test --locked -p voxa-core --test protection` to exercise protected password targets from recording start, focus changes to protected and changed destinations mid-recognition, unknown target capabilities, latching and explicit manual fallback without clipboard staging or insertion. On macOS, `cargo test --locked -p voxa-gpui-prototype preview` also checks the standalone provisional preview view updating and clearing through GPUI notifications. Run `cargo test --locked -p voxa-speech --test transcript_workflow` to drive the real mock streaming and batch-only worker paths through `TranscriptWorkflow`. Run `cargo test --locked -p voxa-core --test recovery` to cover retained-audio retry after worker failure, single-final delivery, duplicate and late result rejection, cancellation cleanup during restart or retry, fresh IDs for new sessions, retry-budget exhaustion and expiry without audio or text in diagnostics. Run `cargo test --locked -p voxa-speech --test recovery` to terminate the real mock worker process mid-session through `WorkerSupervisor`, verify restart and retained PCM replay under a fresh request, deliver one final, and verify cancellation clears retry data and discards late results. On Unix these tests use `/bin/kill`; Windows remains untested for the process-termination recovery path. Run `cargo test --locked -p voxa-core --test triggers` to exercise push-to-talk, tap, double-tap and hands-free toggle routing, including short taps, repeated toggles and long recordings with simulated input. Run `cargo test --locked -p voxa-audio --test triggers` to route the same trigger actions into the main-process audio recorder with the deterministic test-signal backend. On macOS with a real microphone and `ffmpeg`, run `cargo test --locked -p voxa-audio --lib real_microphone -- --ignored --nocapture` after granting microphone access to the terminal or test runner; set `VOXA_TEST_MIC_INPUT` to choose another AVFoundation input if device `:0` is not the desired microphone.

The shared `voxa-core` and `voxa-audio` crates have no native dependencies. On Linux or Windows, run `cargo check --locked -p voxa-core -p voxa-platform -p voxa-audio`; the macOS app and bundle still require Xcode and `./build.sh`.

Run `python3 tests/dependencies.py` to check centralized workspace dependency versions, explicit members and the default, CPU-only and non-macOS dependency graphs. The default feature keeps the legacy Metal build; use `--no-default-features --features inference-cpu` for a CPU-only legacy build. The legacy binary requires an inference feature, so `cargo check --locked --no-default-features` skips that binary; use `-p voxa-core -p voxa-platform` to check the shared crates. CPU-only inference is slower and not runtime-validated, and Linux/Windows desktop speech remains unsupported and untested.

Run `cargo test --locked -p voxa-models` to exercise pinned catalog metadata, checksum verification before atomic installation, offline reuse of verified models, interrupted and oversized downloads, tampered local and downloaded files, removal that preserves alternate copies, invalid artifact rejection, platform path resolution and the streaming `curl` source against a local stub. Run `cargo test --locked -p voxa-audio` to exercise portable capture backend selection, input device enumeration and refresh, system-default and explicit selection, saved-selection restore on restart, unplug/reconnect fail-closed behavior, recording session start/stop/cancel repetition, stale release rejection, failed-start cleanup, finished-capture reaping, drop/shutdown input release, per-session overflow, timestamped test-signal frames, stalled-consumer queue depth, peak depth, dropped-frame reporting and callback offer latency, stop/restart and denied-permission or unavailable-hardware paths without opening a microphone. Its `retention` integration suite also checks replay of exact PCM after simulated worker death, bounded byte/sample/duration overflow without truncation, owner-only Unix temporary permissions, empty audio, success/cancellation/expiry/drop cleanup, deterministic consumed/remaining byte counters, `AppPaths` temporary integration, per-session recovery store cleanup and redacted `Debug` output. Run `cargo test --locked -p voxa-audio --test normalize` to check channel downmix, signed and float sample-format conversion, clipping counts and duration/continuity against 44.1 kHz and 48 kHz fixtures, arbitrary byte splits and partial final-frame flushing, without opening a microphone. Run `cargo test --locked -p voxa-audio --test meter` to check silence, clipping detection, waveform bins, bounded audio-time publication, coalesced slow subscribers, stalled-queue metering and recording frame delivery while a meter consumer never polls, without opening a microphone. Run `cargo test --locked -p voxa-audio --test vad` to check silence and subthreshold input, short phrases with unclipped pre-roll and tails, pauses shorter than the end-of-speech timeout without false stops, configurable boundaries, empty frames and flush behavior without opening a microphone. Run `cargo test --locked -p voxa-speech-engine` to exercise the engine contract with streaming, batch-only, language-limited and custom mock profiles; with `--features parakeet` or `--features whisper` it also exercises missing, incomplete, invalid and unloaded-model behavior without weights. Run `cargo test --locked -p voxa-speech --features parakeet --test parakeet` for missing, incomplete and invalid Parakeet model errors and the worker CLI selection, and run it with `-- --ignored --nocapture` when verified `target/parakeet-unified-en-0.6b-Q8_0.gguf` (or `VOXA_PARAKET_MODEL`) and a synthetic `target/dictation.pcm` clip are present to compare streaming previews and the final transcript against direct transcribe.cpp output, check unload/reload and recover from an incomplete installation, verify CPU preference and GPU-unavailable fallback, and measure repeated switching with active-session protection. Repeat with `--features parakeet-metal` to exercise the Metal build; its ignored `metal_fixture_records_latency_memory_and_cpu_fallback` test records Metal versus CPU load/finalization latency and peak worker RSS. Run `cargo test --locked -p voxa-speech --features whisper --test whisper` for missing and invalid model errors and the worker CLI selection, and run it with `-- --ignored --nocapture` when verified `target/ggml-base.bin` and a synthetic `target/dictation.pcm` clip are present to compare the worker against direct transcribe.cpp output, check offline unload/reload and explicit local model paths, verify CPU preference and GPU-unavailable fallback, verify the Whisper idle timer waits for active decoding, and measure repeated switching with active-session protection; repeat with `--features whisper-metal` for the Metal build and its latency/memory fixture. Run `cargo test --locked -p voxa-core --test workflow` to exercise transformation ordering, toggles, custom script failure and timeout fallback, multilingual text, vocabulary limits and literal rule precedence. Run `bash tests/delivery.sh` for the native clipboard and focus harness, legacy macOS workflow parity, and destination compatibility profiles for native editors, browsers, Electron editors and terminals; see the [destination compatibility matrix](docs/dictation-compatibility.md) for exact environments, expected text, focus behavior, fallback, known limitations and untested platforms. Run `cargo test --locked -p voxa-platform-macos -p voxa-platform-windows -p voxa-platform-linux` for unsent Quartz events on macOS and simulated Windows and Linux key sequences. The portable insertion contract tests run with `cargo test --locked -p voxa-platform --test insertion` and cover Unicode and multiline text, permission loss, focus, protection and unknown-capability changes before and after staging, duplicate paste prevention and explicit copy fallback.

Run `./tests/media.sh` for simulated player state changes, cancellation, Automation failures, manual volume changes and output switches.

Run `bash tests/meeting.sh` with the verified speaker model in the build cache or installed to check a synthetic two-speaker meeting. Next run `python3 tests/integrations.py` for the CLI, MCP and local HTTP API. With the Sortformer fixture in `target/`, run `VOXA_TEST_LIVE_MEETING=1 cargo test --locked live_meeting_fixture` to replay synthesized audio through the microphone channel without opening any devices.

Run `bash tests/tagger.sh` after building the debug bundle to check real model predictions and long dictations.

Run `swiftc -module-cache-path target/swift-tests src/Cleanup.swift tests/CleanupTests.swift -o target/cleanup-test && target/cleanup-test` to check output validation and exercise the local model or its fallback.

Run `bash tests/dictation.sh` with a local Parakeet Unified English model and the verified Whisper Base fixture in `target/ggml-base.bin`. It uses macOS speech synthesis and feeds ten minutes of audio without opening a microphone.

Run `bash tests/import.sh` to check a long synthetic WAV and invalid audio. Spanish M4A and auto detection checks run when verified Whisper fixtures are present in `target/`. Run `bash tests/dashboard.sh` in a macOS desktop session to check navigation, sizing and search with synthetic history. Run `cargo test --locked` for the batching, callback and completion tests. Run `./tests/delivery.sh` to test shortcuts, text rules, history limits, statistics, paste events, clipboard restoration, focus changes, protected fields, missing permissions and held modifiers using simulated accessibility responses. The suite also exercises delayed reads and rich clipboard formats on a private AppKit pasteboard with synthetic data, plus destination compatibility profiles covering native editors, browsers, Electron editors, terminals and unverifiable destinations recorded in the [destination compatibility matrix](docs/dictation-compatibility.md). For a physical replay test without microphone input, quit Voxa and launch `open target/debug/Voxa.app --args --sample-transcript`. Press Control + Shift + V in a blank TextEdit document to insert a sample. A completed dictation replaces that sample. Run `VOXA_SMOKE_PREVIEW=1 ./smoke.sh` after a debug build to synthesize a sentence with macOS and check its streamed transcript. The smoke test uses temporary audio files and requires no microphone.

For a live check, try a normal dictation and replay in TextEdit, cancel a second recording, then change applications before releasing a third recording. Confirm cancellation preserves the previous transcript and a focus change leaves the new transcript available for manual copy. Check that an existing clipboard item returns after an automatic paste.

### Universal Clipboard check

1. With Universal Clipboard enabled on a Mac and a nearby second device, copy a harmless marker on the Mac and paste it on the second device to confirm sharing.
2. With Copy only off, dictate a distinct test phrase into TextEdit. Paste on the second device during insertion and again after two seconds. The phrase should appear only in TextEdit. Paste on the Mac to confirm the marker returned.
3. Repeat with Control + Shift + V to replay. Also try copying new text on the Mac immediately after insertion and check that it survives restoration.
4. Use Voxa’s Copy action, then try another phrase with Copy only enabled. Confirm each intentional copy can be pasted on the second device.

Each executable can be checked independently without starting the other process or opening a window:

```sh
cargo build --locked -p voxa
cargo build --locked -p voxa-speech
target/debug/voxa --version
target/debug/voxa-speech --version
python3 tests/executables.py
python3 tests/packaging.py target/debug/Voxa.app
```

The [Workspace workflow](.github/workflows/workspace.yml) runs formatting, dependency rules and Clippy on Linux, then builds the portable crates and runs the shared crate, platform adapter and model-free speech tests on macOS, Windows and Linux for relevant pull requests and pushes to main. On macOS it also tests the opt-in GPUI prototype. The [Speech IPC workflow](.github/workflows/speech-ipc.yml) runs the model-free worker executable, supervisor and client tests on Linux. CI builds and runs host binaries on each runner; it does not cross-compile or exercise hardware inference, microphone capture or native paste, and the Windows speech worker integration tests are skipped because their supervisor harness currently uses Unix process helpers.

The standalone worker speaks protocol version 1 over stdin/stdout with a deterministic mock engine by default and no microphone, model files or network access; the optional `whisper` feature adds local-only Whisper batch inference through `--engine whisper`. The multiplexed speech client matches asynchronous responses by request ID and surfaces disconnects, configurable deadlines, request and session cancellation and worker failures as typed errors. Run `cargo test --locked -p voxa-speech-protocol -p voxa-speech-transport -p voxa-speech-engine -p voxa-speech -p voxa-speech-client` to verify the wire contract, bounded framing, engine contract with mock capability profiles, mock previews and final results, real worker executable over OS pipes, client against an in-memory mock transport and supervisor against the real worker executable. Add `--features whisper` to the engine and worker test runs for local Whisper contract and worker tests. The worker exits successfully on parent EOF between frames, exits nonzero on a broken stdout pipe or malformed frames without printing private payload bytes, and rejects truncated, oversized or reserved-ID frames. The client tests cover concurrent out-of-order replies, unknown and late request IDs, request and session cancellation, injected late or duplicate replies, configurable timeouts, disconnection while waiting and broken-pipe writes mapped to typed errors. A paused worker exercises request timeout, cooperative cancellation and late-reply discarding. The supervisor tests cover single-child launch, readiness confirmation, lifecycle shutdown, failed launch, malformed and hung handshakes, automatic restart after a crash with model readiness restored, crash during active transcription, retry-limit exhaustion and manual recovery, health-ping timeout detection, forced kill and reaping after the shutdown grace for a frozen worker, session isolation and repeated start and stop leaving no orphan processes, without opening a microphone, loading a real model or accessing the network.
