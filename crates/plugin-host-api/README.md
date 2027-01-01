# plugin-host-api

The format-agnostic data model and traits both plugin backends implement. This
crate has no dependencies; the native hosts, facade, and adapter share its types.

## Responsibilities

- The vocabulary both backends and every caller share: parameters, events, note
  expressions, audio buffers, bus layouts, transport, capabilities, errors.
- The traits a backend implements (`SubPluginMain`, `SubPluginProcessor`) and
  the one a host implements (`HostContext`).
- Staying dependency-free so native backend types cannot enter the shared model.

## Not this crate's job

- **Loading anything.** There is no I/O here, no dynamic library handling, no
  filesystem.
- **Knowing which format is in play.** No VST3 or CLAP type appears in this
  crate; `Format` itself lives in `plugin-host`.
- **Nesting.** No transport forwarding, no latency arithmetic, no slot tables.
- **Windows.** `host-window` owns those.

## Invariants

### The model is shaped after the richer format, not the intersection

CLAP is the richer of the two formats, and the vocabulary here is deliberately
shaped after it. VST3 backends *degrade* to this model; the model is never
narrowed to what both formats can express.

Concretely: `SetValue` and `Modulate` stay separate variants because CLAP keeps
`PARAM_VALUE` and `PARAM_MOD` apart and modulation is non-destructive.
Collapsing them here would delete that capability from every backend, including
the one that has it. The VST3 backend flattens them back together in its own
layer, where the loss belongs.

Parameter descriptors and `SetValue` use plain values with an explicit range.
`Modulate` carries a plain-unit offset. These representations preserve the
declared range and stepped or enum semantics instead of requiring every caller
to convert through `0..1`.

A value that is already normalized, the way a DAW's automation lane holds it,
travels as `SetNormalized` rather than being turned into a plain value first.
Only the backend knows how its format normalizes: VST3 through the plugin's own
curve, CLAP linearly across the declared range. Mapping it anywhere else would
lose the plugin's taper and steps.

Where a format genuinely has nothing to offer, the answer is `None`, never a
guess — `VoiceInfo` comes from CLAP's `voice-info` and a VST3 sub-plugin reports
`None`.

### Event and configuration payloads carry no native handles

No `ComPtr`, raw pointers, references, `Arc`s or callbacks appear in event payloads.
The host's services reach a backend through one injected trait, `HostContext`,
which an out-of-process backend forwards as messages. `HostError` is a flat
owned enum for the same reason, down to the message of `InvalidState`. This is
what keeps an out-of-process backend a drop-in substitution rather than a
rewrite.

A borrowed return — `params()`, `host_name()` — is a view of state the calling
side keeps; an out-of-process backend answers it from its own copy.

Two consequences worth stating outright:

- **Audio buffers are flat, not slice-of-slices.** A nested slice cannot live in
  shared memory. One region per direction, main bus first and each aux bus
  packed after it.
- **`AudioConfig` and `AuxBuses` are `Copy` and carry no pointer**, which is why
  `MAX_AUX_BUSES` is a fixed ceiling rather than a `Vec`.

### There are no single-shot getters

Reads are batched by construction: `params()`, `snapshot()`, `io_layout()` each
return everything in one round trip, and there is no `param(id)` or per-bus
accessor anywhere in the API. This is not a convenience — it is what stops the
boundary from becoming chatty enough that IPC stops being viable.

The one exception is text conversion, `param_to_text` and `param_from_text`. It
is asked for one value at a time, at the pace a user moves a control, so there
is nothing to batch.

### Main-thread and audio-thread surfaces are different traits

`SubPluginMain` and `SubPluginProcessor` are separate. `activate` returns an owned
`Processor` that retains the native instance, module, and callbacks needed for
processing. `Processor::deactivate` consumes that activation directly; there is
no separate destination instance to confuse with the instance that created it.
An active instance rejects another activation and state restoration.

`SubPluginMain` is deliberately not `Send`: both formats pin these calls to the
thread that created the instance.

`MainThread<T>` restricts both access and destruction to its creation thread.
Releasing it, or a `Processor`, from another thread only marks a preallocated
return record. Hosts call `reclaim_main_thread()` from their main-thread pump
and during shutdown. Returning a processor on its owner thread reclaims it
immediately. Processing uses its retained trait pointer directly, without
reference-count updates or registry lookups.

The owner thread drains returned resources when it exits. Resources still held
by other threads are retained if their owner exits first: destroying them on an
arbitrary thread would violate their contract. A normal shutdown returns active
processors and reclaims them before the owner thread or its host module exits.

### The host's services are injected, never assumed

The caller injects `HostContext`; a backend implements its format's native host
objects around those services. For example, `vst3-host` constructs
`IHostApplication` and component-handler shims without choosing the caller's
restart or parameter-edit policy. A standalone host and the nested wrapper use
the same traits.

### Processing and metadata contracts

Both backends validate `AudioConfig` at activation and check every `AudioBuffers`
view against that configuration before constructing native pointers. Mismatched
blocks return `Error` with cleared audio; zero-frame blocks do not call native DSP.

`AudioConfig::max_input_events` is the caller's bound on the events one
`process` call is handed. Backends reserve their input buffers for it at
activation and reject a longer batch whole, before any of it reaches the plugin.
A borrowed `BlockEvents` checks order and offsets once for each input slice.
`AudioBuffers::prepare_input` also checks activation bounds before either
backend can convert events or consume pending edits.
After `ProcessStatus::Error`, reset held-note state before resuming processing.

Prepare `EventSink::with_capacity` off the audio thread. `push` never grows it;
failure is sticky in `overflowed()` until the caller clears the collection interval.
Backends append call-relative events and propagate native output capacity loss.
The caller owns timestamp rebasing and recovery from incomplete output.

Call `SubPluginMain::tick_and_refresh` on main even without an editor. It runs
one callback turn (`tick`) and applies pending descriptors (`refresh_metadata`).
A descriptor retry alone leaves new callbacks for the next turn.
The result is `Unchanged`, `Refreshed`, or
`NeedsDeactivation`. Return the processor and retry when required, then rebuild
from the updated descriptors before activating. Failed updates remain pending.
`io_layout` only reads; request desired main widths explicitly with
`request_main_bus_channels` while inactive.

`NoteEnd` represents native voice completion. `io_layout().note_inputs` lists native ports in order,
including unrouted buses. Each input exposes its supported and preferred
dialects, routing availability, and `reports_note_end()`. A caller's note-off reclamation policy for other ports must
track actual deliveries; it must not fabricate native completion events.

`activate(config)` selects the first VST3 event input if available and all
routable CLAP inputs. Use `activate_with_note_inputs(config, Some(&[1, 3]))`
to select native inputs 1 and 3, or an empty slice for none. `routable`
describes which inputs can be selected. Events keep their native port numbers.
An all-port release may expand to several events, so reserve enough input
capacity for the expanded batch. Overflow fails the block before processing.
VST3 note-offs require a concrete channel and key. A release targeting
an enabled bus without that address fails the block and requires a reset.

`NoteEvent::Choke` targets one concrete input. CLAP uses a native note choke
or MIDI pedal and channel-mode messages according to the port's dialect.
VST3 can release sustain and sostenuto parameters mapped exclusively to that
input. Supply individual note-offs for held VST3 notes as well.

Note identities remain optional. A missing `note_id` is not replaced by a key
number, and negative port, channel, or key selectors retain their wildcard
meaning where the event supports it. MIDI 1 encoding is a separate conversion;
it cannot represent all native note identities and expression targets.
A release with a wildcard channel or key on a MIDI-only input (or a wildcard
port including one) fails the block. Reset the processor and note tracking
on `ProcessStatus::Error` to prevent stuck notes.
