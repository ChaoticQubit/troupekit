# Android demo app

A support agent built on troupekit with platform Android views: it answers from bundled support articles, streams its answer, and resumes a run after the app is force-stopped. It uses no Compose, no WorkManager and no AndroidX at runtime.

## Run it

1. Build the AAR once from the repository root: `cargo xtask build-aar` for an arm64 device or emulator, or `cargo xtask build-aar --emulator` to add x86_64 for an x86_64 emulator.
2. Start an emulator or connect a device, API 26 or newer, whose ABI the AAR includes.
3. In `examples/android`: `../../bindings/kotlin/gradlew :app:installDebug`.

End-to-end tests: build the AAR with `cargo xtask build-aar --emulator` for an x86_64 emulator, then `../../bindings/kotlin/gradlew :e2e:connectedAndroidTest` from `examples/android`. They run from a separate test APK that drives the app through the accessibility tree. That way `am force-stop` of the app does not stop the test. They use a scripted model, so they need no model file and no network.

The tests launch the app with the `scripted` extra. In debug builds that swaps in a scripted model, which looks up the articles and then streams a fixed answer. Release builds do not contain it. With the `resumeForBudgetMs` extra, Send starts the run and leaves it to the job window, which runs for that many milliseconds. The `scriptedGapMs` extra (0 to 10000, default 800) sets the pause between answer deltas, so a slow accessibility read still sees a partial answer. A scripted launch also shows `builds N`, the number of agents built in the process, so a test can check that a key change mid-run rebuilds the agent for the next call.

## What the app uses

- **Persona and articles:** `crates/troupekit/examples/support/support.toml` and its `docs` folder, packed as assets. The articles are copied to `files/docs` before the agent is built.
- **Database:** `files/troupekit.db` holds checkpoints, the article index and the remembered facts.
- **Run id:** stored in SharedPreferences until the answer is shown.

## Which model answers

- **On-device, LiteRT-LM**: when a `.litertlm` model file is present in the app's files folder. The app never bundles a model. Download it at first launch, or push it for testing (`adb push gemma3-1b-it-int4.litertlm /data/local/tmp/`, then import it). The Gemma weights come under the Gemma license.
- **A cloud model** otherwise. Tap "Key" and paste your API key. It is encrypted with an AES-GCM key held in the Android Keystore. Only the ciphertext is stored, and the key is never part of the APK.

## Kill and resume

The app saves the run id the moment a run starts and a checkpoint after every step. Force-stop it mid-answer and open it again: it resumes the same run from the last checkpoint and shows the answer once. A step that was running when the app died runs again.

## Background window

A `JobScheduler` job (id 1) resumes an unfinished run for up to 25 seconds once a network is available, then saves and stops. Android decides when the job runs. Leave one model call of slack inside your own windows: a step in flight always finishes.

## Knowledge embedder

Android ships no on-device text embedder, and the persona's cloud vendor has none in the catalog. The demo indexes its articles with `HashEmbedder`, a word-hash embedder that runs offline, on every model path. It finds articles by shared words, not by meaning.
