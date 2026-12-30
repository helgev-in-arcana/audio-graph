# Local changes to nice-plug 0.4.2

The source, tests, manifests and README come from the [0.4.2 crate](https://crates.io/crates/nice-plug/0.4.2).
The SHA-256 of the published archive is `3f47be74bed3e8aa17bb055d4ff89af1fb016aa0d2756cd9b6c029a3743676a5`.
The [ISC license](LICENSE) comes from [the corresponding upstream commit](https://codeberg.org/RustAudio/nice-plug/src/commit/91ba75d20c43ca0cd21afa802d0ae8c0511f48ed/LICENSE).

Only four source files differ from the published crate.

- `src/wrapper/vst3.rs` and `src/wrapper/clap.rs` expose the optional, per-instance `state_change_flag`.
- `src/wrapper/vst3/inner.rs` and `src/wrapper/clap/wrapper.rs` check it on the host thread after a plugin task releases its executor lock.
  The VST3 wrapper queries [IComponentHandler2](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivsteditcontroller.h) and calls `setDirty(true)`.
  The CLAP wrapper uses [clap_host_state](https://github.com/free-audio/clap/blob/main/include/clap/ext/state.h) and calls `mark_dirty`.

To review the changes, run `git diff --no-index <unmodified-crate>/src vendor/nice-plug/src`.
When upgrading, check whether upstream offers an equivalent notification for non-parameter edits.
Run `cargo test -p audio-graph-plugin --test host_dirty` and repeat the Sonar save and reopen checks in [the verification notes](../../dev/v0.2.0/progress.md).
