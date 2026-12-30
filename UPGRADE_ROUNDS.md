# Ember upgrade rounds

Rounds 1–10 record the preceding pass; this pass's additional twenty rounds
are numbered 11–30.

1. **Prefix validation** — absolute runtime prefixes reject controls and lexical
   parent traversal while allowing spaces, Unicode, repeated separators, and
   harmless dot components.
2. **Binary-directory validation** — install/uninstall share the boundary and
   explicit empty `--bin-dir` no longer falls back silently.
3. **DESTDIR confinement** — unsafe staging roots fail before build or writes,
   preventing concatenated paths from escaping the package tree.
4. **Explicit root staging** — `DESTDIR=/` retains staged cache/PATH behavior
   after normalization.
5. **Dependency preflight** — transactional and desktop helper commands are
   checked before building or changing the destination.
6. **Atomic binary replacement** — a mode-`0755` temporary is created beside
   the target and renamed without following a hostile destination symlink.
7. **Pre-commit cleanup** — the active temporary is registered in an EXIT trap
   and cleared only after rename commits the binary; later resource failures do
   not imply binary rollback.
8. **Atomic desktop replacement** — desktop output uses an unpredictable
   same-directory temporary rather than a predictable `.new` pathname.
9. **Remote-host semantic gate** — one application gate combines visual-text
   safety and byte budgets with the shared argv/session/deploy/path schema;
   app text checks precede shared diagnostics, and picker, connection argv, and
   remote filesystem operations all re-run it.
10. **Non-destructive resource bound** — invalid drafts and entries after the
    first 128 round-trip unchanged for repair, while runtime surfaces explain
    why they are unavailable and Settings disables Add at the active limit.
11. **Install-source preflight** — desktop, metadata, SVG, and both PNG inputs
    are verified as readable non-symlink regular files before build/write.
12. **Non-empty descriptor input** — a zero-byte prebuilt binary is rejected
    before the old executable changes.
13. **Scoped staging ancestry** — non-root DESTDIR spellings are normalized and
    their full existing component chains reject disguised symlink roots before
    install/uninstall; normal host prefix links remain supported. This is a
    point-in-time preflight rather than a concurrent-race claim.
14. **Atomic AppStream/SVG commit** — public assets are staged beside their
    targets with mode 0644 and renamed into place.
15. **Atomic raster icons** — both shipped PNG sizes share that commit boundary.
16. **Desktop command structure gate** — canonical Exec/TryExec cardinality and
    absence of alternate commands are checked before rename.
17. **Unset-PATH resilience** — successful installs no longer trip nounset in
    post-install advice.
18. **Hostile-resource contracts** — tests cover zero-byte input, DESTDIR
    ancestor escape, and destination-link replacement without victim writes.
19. **Index-neutral private errors** — helpers lacking a list index use a safe
    neutral host label instead of inventing “remote host #1”.
20. **Bounded picker rows** — at most 256 drafts render per frame; entry 129 is
    still visible and later drafts are explicitly reported as retained.
21. **Bounded settings rows** — the Remote editor uses the same rendering cap
    without shrinking the underlying draft vector.
22. **Active selector cap** — file-tree and tab-menu execution choices expose
    only the first 128 profiles.
23. **Borrow-only picker input** — rendering no longer clones every full remote
    draft on every frame.
24. **Actionable save summary** — success feedback separately counts invalid
    active drafts and over-limit retained drafts.
25. **Shared problem accounting** — normalization and UI diagnostics use one
    active-invalid/inactive-retained calculation.
26. **Real disk round trip** — an atomic private config save/reload proves an
    invalid draft and the 129th entry both survive exactly.
27. **Neutral-label regression** — the disk fixture also proves an empty
    name/target produces bounded non-indexed runtime text.
28. **No-silent-truncation notice** — lists beyond 256 remain saved byte-for-byte
    unchanged and the picker/editor disclose their omitted count.
29. **Consumer fail-closed evidence** — remote-fs tests reject relative paths,
    missing/high indexes, and invalid runtime hosts before spawn; gate tests
    prove oversized/RLO deploy drafts are rejected without echoing raw bytes;
    Settings preflights deploy/user/argv budgets by reference before cloning a
    bounded draft for shared validation.
30. **Documented repair contract** — README now specifies bounded rendering,
    active limits, retained drafts, and atomic public-resource installation.

Block Mode convergence continues with rounds 31–37:

31. **Stable projected endpoints** — normal text selections retain exact
    raw-cell or empty-row identity and re-resolve after a compatible
    collapsed-plan update; a trimmed trailing-blank cell fails closed.
32. **Selection fail-closed matrix** — column selection, width changes,
    effective-collapse changes, evicted identities and ambiguous reflow still
    clear instead of silently selecting different terminal bytes.
33. **Walkable block search** — `Shift+Enter` reveals a hit, selects the next,
    and keeps the query open; plain Enter remains reveal-and-close.
34. **Virtual result widgets** — fixed-height virtualization renders only the
    visible result rows while keyboard, wheel and scrollbar navigation still
    span all 500 hits; stationary hover cannot steal keyboard selection, and a
    retained background-refresh anchor does not recenter pointer browsing.
35. **Actionable integration diagnosis** — empty block actions and search tell
    a marked-but-empty pane from a shell that never emitted OSC 133, and only
    the latter points to the jsh installer.
36. **Single-pass cold planning** — history/grid layouts now stream directly
    into placements and reuse logical-group scratch without changing the
    incremental projection or cache identity contracts.
37. **Current shared security pin** — the exact `jterm_core` revision advances
    to `0f47569`, adopting AI origin/credential/no-proxy validation while retaining the
    established block lifecycle API.

AI chat store convergence adds rounds 38–48 (2026-08-29):

38. **Store moved into the shared core** — `src/ai_chat_store.rs` is now a
    76-line shim over `jterm_core::ai::chat_store`; ember's ~900-line port of
    anvil's multi-chat store and the tests pinning it are gone, and all four
    terminals run the same 1,888-line union (47 tests).
39. **Compaction before serialising** — `persist_encoded` builds its snapshot
    with `snapshot_for_persistence`, so a library that outgrew the schema's
    envelope compacts on the way out instead of returning `SnapshotInvalid`
    forever and taking every later chat down with it.
40. **Truncation travels back to the live chat** — the durable view is a clone,
    so the written snapshot is folded back with `sync_truncation_markers`; the
    chat row and status line say what the file could not keep instead of a
    short saved copy looking complete.
41. **Busy-chat policy is a construction-time choice** — `new_store` and
    `restore_store` both pin `BusyChatPolicy::Refuse` (ember's panel has no
    cancel-then-mutate step) and a test pins both paths, while the persistence
    clone uses `recover_retry_payload_detaching` so flattening the copy leaves
    the live request and its draft alone.
42. **Save failures are visible** — `PersistOutcome::Failed` carries a sentence
    to the panel instead of only a `log::warn` a GUI launch never shows, and a
    window that will never write — a non-owner instance, or a blocked restore
    refusing to overwrite an unreadable file — says so above the conversation.
43. **The suggestion card can be dismissed** — `SuggestionUiOutcome` gained
    `Dismissed`; Dismiss, Escape and the window ✕ were all no-ops because only
    a successful insert or closing the bound terminal cleared the session and
    `show` re-rendered the card next frame. Dismissing now also cancels the
    in-flight request nothing would otherwise harvest.
44. **Per-session suggestion generation** — `generation` was the constant `1`
    on every session, so the reply guard and `complete_accept` both compared
    `x == x` and every card shared one egui window id; a monotonic counter
    makes a stale reply or accept-effect provable.
45. **Ask-AI palette mode fails closed** — `?` replaces the command list with
    one AI row; an empty request accepts nothing rather than dispatching the
    highlighted command, an oversized one is refused with the reason on screen,
    and the raw query is trimmed first so a leading space cannot silently drop
    back into ordinary command matching.
46. **Family AI chord** — `Ctrl+Shift+Alt+A` opens the read-only chats library
    as `ai_chat:toggle` and `agent:toggle` moves to the family's `Ctrl+Alt+G`;
    ember was the one terminal where that gesture opened the panel that runs
    commands. A test pins the pair, the singular id, and `jterm_core`'s
    canonical storage/display spelling.
47. **History cwd bound matches the shared writer** — `MAX_HISTORY_CWD_BYTES`
    rises from 4 KiB to the 16 KiB `jterm_core::command_history` writes with, so
    a deep directory is no longer silently persisted as `cwd: None` and a
    sibling terminal's cwd is no longer erased on read.
48. **Neighbour-timing spawn retry** — the PTY hangup test retries briefly on
    `ETXTBSY` instead of failing the run when a sibling test forks while its
    script is still open for writing.

Verification: `bash scripts/test-install-paths.sh`, Ember config tests, and the
full workspace formatting/check/Clippy/test gates. Rounds 38–48 were checked
with `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets
--all-features -- -D warnings`, and `cargo test` (1,264 unit tests plus the
native worker end-to-end test, zero failures); `scripts/` is untouched by this
pass.

Command-correction convergence adds rounds 49–59 (2026-08-29):

49. **Engine moved into the shared core** — `src/command_correction.rs` is now
    an 889-line shim over `jterm_core::command_correction`. Ember's 2,335-line
    copy of classification, token extraction, ranking, the safety gate, the
    prompt, the reply parser, the helper-trust predicate, the probe layer and
    the request epoch machine is gone; all four terminals ran the same engine
    (7,852 lines between them), all four had drifted, and the core now carries
    their union in 3,937 lines. Only ember's egui card, its focus/arming rules
    and the PTY effect stayed.
50. **One helper-trust predicate for the family** — helper resolution goes
    through `jterm_core::helper::trusted_component`. Ember's own
    `owner == euid || mode & 0o022 != 0` called a binary owned by a *third*
    user at mode 0755 trusted, and resolution reached it by scanning the user's
    `PATH`, so a hostile `bash` earlier on `PATH` was spawned automatically by
    any failed command. Clamping the child's `PATH` was never a defence: the
    helper was itself the hostile binary.
51. **Helpers work again as root** — the same expression made `owner == euid`
    true for every root-owned system binary, so under `sudo ember` or in a
    container every helper was refused and `apt-cache pkgnames` could never
    run, silently. The shared predicate exempts euid 0 and keeps refusing a
    non-root user's own writable file.
52. **Pipe-to-interpreter rule** — `syntax_markers` only asks whether a marker
    is *present*, so against an original that already contained a pipe,
    appending `| sh` introduced no new marker and passed the superset check.
    Ember had no separate check at all. The shared rule splits the pipeline
    quote-aware and compares the set of interpreter stage names, pinned by a
    test against jagent's own lexer, so `|  sh`, `| /bin/sh`, `| zsh`,
    `| busybox sh` and `| xargs -n1 sh -c` are refused while
    `ls | gerp foo` → `ls | grep foo` is still offered.
53. **Consent is a construction-time type** — ember was the only copy that
    honoured `ai_share_command_context` before shipping the failed command, the
    cwd and up to 8 KiB of output, and that behaviour is now the family's
    `ContextSharing`, with no `Default` and a `ConsentProof` the prompt builder
    demands. Ember's observable behaviour is unchanged; the shim no longer
    conditionally builds the client but lets the policy refuse before the
    provider stage.
54. **The card renders only sanitised text** — the provider's `message` used to
    be interpolated raw into `ui.label` one line above the pre-filled,
    auto-focused command field, so a reply carrying U+202E could reverse the
    rendered order of the prose beside it. Every string now arrives through the
    engine's display accessors, collapsed to one line with controls and bidi
    replaced by U+FFFD, and inline feedback is bounded to 200 characters.
55. **Destructive drafts are labelled, and the action label matches the action**
    — `is_dangerous` gates only the direct-run decision, whose verified conjunct
    is false for every AI and target-output proposal, so `rm -rf ~/work` always
    reached the card and ember drew it in the same chrome as `git status`. The
    `⚠ destructive` label is recomputed after each frame's edit, and the primary
    button's label is now computed after that edit too, so it can no longer be
    one frame stale relative to what the button does.
56. **Only a shell-reported completion raises a card** — a `BoundaryInferred`
    block attributes stale scrollback and a guessed status to a command, so the
    classifier could read "command not found" out of the *previous* command's
    output. Ember's execution journal, Agent panel and long-command toast all
    already refused such a completion; this surface was the exception.
57. **The declared 16 KiB budget is enforced at classification** — a longer
    command line is declined rather than classified, ranked, probed and
    prompted about; ember relied on `review_input`'s 256 KiB cap. The provider
    payload's cwd handling changed shape with it: an over-4 KiB cwd is
    sanitised and truncated rather than replaced by `.`, and an absent cwd is
    sent empty rather than as `.`.
58. **A closed helper set** — the programs this surface may execute narrowed
    from the `{apt-cache, bash, sh, sleep, head}` name allow-list to two
    `TrustedHelper` constants. `sh`, `sleep` and `head` were in the production
    allow-list only so one unit test could exercise `run_capture`'s bounds; that
    test now lives in the core behind its own fixtures.
59. **Current shared security pin** — `jterm_core` advances to `badcce2`, the
    revision that introduces `command_correction`; `jagent` is unchanged at
    `f9383ec`, and the only other `Cargo.lock` movement is `fuzzy-matcher`
    appearing under `jterm_core`, a crate ember already depends on directly.

Rounds 49–59 were checked with `cargo fmt --all -- --check`, `cargo clippy
--locked --all-targets --all-features -- -D warnings`, and `cargo test --locked`
(947 library tests, 1,248 binary tests and the native worker end-to-end test —
2,196 total — with zero failures) against the published core revision. The
module's own suite went from 23 tests to 7 as twenty engine duplicates moved to
the core; `scripts/` is untouched by this pass.

Workflow convergence adds rounds 60–69 (2026-08-29):

60. **An undefaulted argument may no longer be left blank** — the family-wide
    defect this round exists for. `render` was always supposed to refuse a
    declared argument that has no default and no value, and ember, anvil and
    frost each unit-tested that guard; every UI in the family then pre-seeded
    each declared argument with `""`, so it never fired. `kill -9 {{pid}}` with
    an untouched Pid field inserted `kill -9 ` at the prompt. The contract is
    now stated once — an empty value is meaningful only if the file declares it,
    `default = ""` included — and enforced twice: in `render`, against the
    values map itself, so a caller that pre-seeds cannot seed past it, and in
    `ArgsForm`, which keeps Unset and Supplied apart in the type system so the
    dialog can mark outstanding rows with `*` and print `* needs a value` before
    Enter is pressed. Emptying a *defaulted* field stays a deliberate empty
    value; emptying an undefaulted one is a missing value. Whitespace-only
    counts as blank.
61. **The bundled example the rule would have missed** — `docker-tail-logs.yaml`
    declared `default: ""` for its required `container` argument, which under
    the new contract is an explicit empty value: round 60 would not have fired
    on the library ember ships, and the palette would have inserted
    `docker logs -f --tail 100 `. The empty default is removed and `container`
    is a required argument. Every other bundled argument declares a real
    default, so it is the only shipped file the rule touches.
62. **One bundled library across the family** — `diff -rq scripts/workflows` is
    now clean between anvil, ember, forge and frost. Ember's copy is unchanged
    apart from round 61; forge's had diverged in five of six files, and
    substantively in `find-large-files.yaml`, so name-keyed first-wins dedup
    resolved "Find large files" to a different command there than here.
63. **Engine moved into the shared core** — `src/workflows.rs` is now a
    241-line shim (127 before its tests) over `jterm_core::workflows`, and
    `src/workflow_picker.rs` an egui shell over the core's `WorkflowPicker` and
    `ArgsForm`; ember's workflow surface goes 1,151 → 590 lines. The five-tier
    search path, the bounded reader, both serde parsers, the eleven budgets,
    validation and the template engine leave the repo. All four terminals read
    the same files from the same directories out of four separately drifted
    copies — anvil 1,164 lines, forge 801, ember 1,151, frost 1,143 — so a
    divergence in one app was a divergence in what a user's file *meant*.
64. **Discovery policy is injected, not assumed** — the XDG backend (ember and
    frost ask the `dirs` crate, anvil and forge ask glib, and the fallback
    chains differ), the app segment, `LoadOrder` and the dev-tree root are all
    required arguments with no `Default`. `env!("CARGO_MANIFEST_DIR")` resolves
    against the compiling crate, so moving it into the core would have pointed
    all four apps at a directory that does not exist while their bundled-library
    tests kept passing. `SearchPathSpec::for_current_app` returns `Option`
    rather than silently resolving to the neutral `jterm` identity when
    `identity::init` has not run — which is every unit test.
65. **Load order is stated once** — the picker no longer re-sorts the entries it
    is handed. `workflows::LOAD_ORDER` is `ByName`, so the visible ordering is
    byte-for-byte what it was, but changing the loader now actually changes the
    overlay instead of being overwritten by a second `sort_by`.
66. **A padded argument name is rejected at load** — `name = "pid "` used to
    load clean and bind nothing, because placeholder names were trimmed and
    declared names were not: `{{ pid }}` rendered as the literal `{ pid }`, the
    missing-value check called the form complete, and the typed value was
    dropped between the dialog and the prompt. Both sides of that lookup are now
    held to the same spelling.
67. **`{{` and `}}` nest** — the close scan used to run to the end of the
    template, so an unterminated `{{` claimed a later placeholder's `}}`.
    `awk '{{print $1}' {{log}} | sort -u` rendered as
    `awk '{print $1}' access.log | sort -u`: a different, executable awk
    program. Nested JSON bodies such as `-d '{{"a":{{"b":1}}}}'` are unaffected.
68. **A skipped file is logged safely and visibly** — ember wrote
    `path.display()` and the parser's message raw into `log::warn!`, and a TOML
    error quotes the offending source line back verbatim, so a workflow file
    chose the ESC/BEL/bidi bytes that reached whatever tty was tailing the log.
    Both halves are now sanitised and bounded. The line itself stays: a workflow
    that vanishes from the palette without one is indistinguishable from one
    that was never installed.
69. **Current shared pin** — `jterm_core` advances to `790d06a`, the revision
    that introduces `workflows`; `jagent` is unchanged. `serde_yaml_ng` leaves
    ember's manifest and reappears under `jterm_core` in the lock, which is the
    lock's only other movement. No new crate enters the build, and
    `fuzzy-matcher` stays a direct dependency for the history picker and command
    palette.

Rounds 60–69 were checked with `cargo fmt --all -- --check`, `cargo clippy
--locked --all-targets --all-features -- -D warnings`, and `cargo test --locked`
(931 library tests, 1,234 binary tests and the native worker end-to-end test —
2,166 total — with zero failures) against the published `790d06a` core. The
workflow module's own suite went from 21 tests to 5 as sixteen engine duplicates
moved to the core, and the picker's from 6 to 8. `scripts/` is otherwise
untouched by this pass; `scripts/workflows/docker-tail-logs.yaml` is the one
data file it changes (round 61), and no GUI session was run — the dialog changes
are covered at the state layer only.

Workflow observability adds round 70 (2026-08-30):

70. **A refused file is visible without a log terminal** — the picker refresh
    now carries a bounded list of workflow-looking files the shared loader
    rejected and raises a one-line status toast when that path set changes.
    Paths and parser reasons are attacker-controlled display text, so both are
    escaped and capped before egui receives them. Reopening over the same broken
    set is silent; fixing it clears the snapshot so a later regression is
    announced again. This brings ember's synchronous picker to the refusal UX
    anvil already exposes without changing discovery or rendering semantics.

Toolchain gate maintenance adds round 71 (2026-08-30):

71. **Rust 1.96 keeps the strict Clippy gate green** — the stale SSH Files
    result guard now spells “missing pending request or mismatched token” with
    `Option::is_none_or`. This is the exact inverse of the former
    `!is_some_and` predicate, but avoids the new `nonminimal_bool` warning that
    made the repository's `-D warnings` release check fail before reaching this
    round's code.

Desktop-install parity with Anvil adds round 72 (2026-08-30):

72. **XDG data-directory symmetry** — install and uninstall now honor
    `XDG_DATA_HOME` and the explicit `--data-dir` override for launcher,
    AppStream, and icon paths; the same validated runtime base is prepended by
    `DESTDIR`, so packaging metadata never leaks the staging root.

Remote-probe target safety adds round 73 (2026-08-30):

73. **Dangling links still occupy remote names** — every remote creation,
    rename, copy, upload, and archive-extract probe now treats `-L` as occupied
    alongside `-e`. A dangling destination link can no longer make `mkfile`
    create its target outside the directory the user selected, or be silently
    replaced by another operation that promises no overwrite.

Nonblocking remote type discovery adds round 74 (2026-08-30):

74. **`stat` never reads a special leaf** — the probe now classifies links
    before directories and runs `wc` only for a non-link regular file. A FIFO,
    socket, or device still counts as an occupied destination (`f 0`) but can no
    longer stall a paste preflight waiting for content; a link to a directory
    also remains `l`, matching the listing protocol.

Root-directory transfer parity adds round 75 (2026-08-30):

75. **Root children have a real tar parent** — packing `/name` now normalizes
    the empty result of `${p%/*}` back to `/`, matching Anvil. Remote folders
    directly below the filesystem root therefore use `tar -C / name` instead
    of failing with an empty `-C` operand.

Local no-overwrite commits add round 76 (2026-08-30):

76. **The final rename is the existence check** — local Rename and downloaded
    file publication now commit with Linux `renameat2(RENAME_NOREPLACE)`.
    Creating the destination between the earlier friendly check and the commit
    can no longer be overwritten; unsupported kernels/filesystems fail closed.

Exclusive transfer staging adds round 77 (2026-08-30):

77. **Reserve before spawn** — every local transfer staging file now opens with
    owner-only `create_new` before its producer process starts. A preplanted
    hidden symlink is rejected rather than followed and cannot truncate its
    target; failure to reserve the name also cannot leave an unobserved child
    process behind, a permissive umask cannot expose partial content, and the
    published regular file retains mode 0600.

Transactional directory downloads add round 78 (2026-08-30):

78. **Extract privately, publish once** — downloaded tar streams now unpack in
    a fresh mode-0700 same-parent directory, require exactly one matching
    directory root, and commit it with `RENAME_NOREPLACE`. A destination that
    appears during the stream is neither merged with archive content nor
    recursively removed by error cleanup; only private staging is cleaned.

Bounded transfer staging names add round 79 (2026-08-30):

79. **Keep private names short and collision-safe** — file and tar staging now
    uses a fixed-size, process-unique basename instead of appending a suffix to
    the user-controlled entry name, so a valid 255-byte component no longer
    fails with `ENAMETOOLONG`. Each candidate is reserved owner-only with
    exclusive create; an occupied path is retried without unlinking it or
    starting a producer, and an internal candidate can never alias the source
    or final destination it protects. Cleanup is bound to the reserved inode,
    so a path replaced after reservation is left intact.

Exclusive relay scratch adds round 80 (2026-08-30):

80. **Reserve once across both relay legs** — remote-to-remote file and tar
    relays now hold one owner-only `StagedFile` from the source stream through
    the destination upload. The relay no longer derives and unconditionally
    removes a guessed `/tmp/ember-fs-relay-*` path before opening it; occupied
    candidates are skipped and RAII removes only the inode actually reserved.

Identity-bound extraction cleanup adds round 81 (2026-08-30):

81. **Pin the private extraction inode** — every directory-download staging
    root now retains an `O_DIRECTORY|O_NOFOLLOW` descriptor. Drop compares its
    device and inode with the current path before recursive removal, so a path
    moved away and replaced during extraction cannot redirect cleanup into the
    replacement tree; collision retry and mode-0700 isolation remain intact.

Atomic remote file publication adds round 82 (2026-08-30):

82. **Receive privately, hard-link once** — probe v5 `put` now reserves a short
    mode-0700 directory beside the destination, writes stdin to its mode-0600
    payload, and publishes with `ln -T`, whose hard-link creation atomically
    refuses an existing name. The old predictable `"$p.fspart.$$"` redirection
    could follow a planted symlink, exceed `NAME_MAX`, and the final check plus
    `mv` could still overwrite a destination created in between; all three
    paths now fail closed and private staging is cleaned without touching a
    colliding candidate.

Shared-core repin to `9f94f77` (jagent `bdc8023`) adds rounds 83–87
(2026-09-05):

83. **Durable output is bound to the Start the terminal saw** — the shared
    journal's `CompletedExecution` no longer carries a bare `id`; it carries an
    `ExecutionLifecycle` whose only constructor demands `id`, `session_id`,
    `seq` and `started_at_ms` from one OSC 133 `C` packet. Ember's decoder now
    reads those three Start-identity slots, honours them on `C` only — jsh
    emits none of them on `D`, and a token assembled at completion would name a
    generation nobody observed — and carries them on `CommandRecord` and
    `CompletedCommandOutput`. The identity is captured on the first `C` for a
    record and never rebound by a second. Ember's own `local:{sequence}` ids
    fail `is_valid_jsh_execution_id`, so a shell that reports no identity
    produces no journal row rather than a mis-keyed one.
84. **Every OSC 133 slot is single-assignment** — aliases name one semantic
    slot, and a repeated slot now degrades to absent instead of last-wins, so a
    second spelling of `id`, the command, the cwd or the duration cannot
    overwrite the honest first one. The truncation disclosure fails closed the
    other way: a repeat means truncated, because "absent" would re-enable
    replay of a partial command through the block menu's re-run gate. An
    unrecognised `cmd_truncated` value is inexact, not complete, and the
    disclosure is now honoured on `A` and `B` as well as `C` and `D`. A second
    exit slot reports no status at all, so `D;1;exit=0` can no longer turn a
    reported failure into a reported success.
85. **One set of OSC 133 budgets and one cwd rule** — per-field byte caps are
    `jterm_core::parser`'s constants rather than a fourth per-app set, so
    ember's decode and `CommandMeta` cannot disagree about whether a packet
    carried a field. Recorded cwds — from OSC 133 `C`/`D` and from OSC 7 — go
    through `is_valid_jsh_cwd`: 4 KiB, non-empty, no controls, no visual
    spoofing. That value is drawn in the pane header, cloned onto every command
    record and handed to a new session as its working directory, and it was
    stored with no length bound and no character rule. Execution ids are held
    to the shared parser's visual-spoofing rule too.
86. **PTY-authored text is bounded and sanitised where it leaves the terminal**
    — OSC 9/777 notification title and body are sanitised with the shared
    review-input class before they reach `notify-send` and a desktop
    notification server that applies none of this terminal's display rules; an
    OSC 0/2 window title is bounded where it enters terminal state rather than
    only where it is drawn, and is no longer deep-cloned under the terminal
    mutex once a frame. `/etc/hostname` is resolved once per process instead of
    on every OSC 7 naming a non-local host from the PTY parse loop, and the
    Block Search overlay reads its id-to-sequence join from the cache built for
    it instead of rebuilding it, with up to 1024 `String` clones, every frame.
87. **A supply-chain gate ember did not have** — `deny.toml` and
    `.cargo/audit.toml` state the licence, ban, source and advisory policy;
    `scripts/security-check.sh` runs the locked-graph, cargo-deny, RustSec
    (`--deny warnings`) and shellcheck passes that frost and forge already had,
    and CI's audit job runs through it. The installer, uninstaller and their
    path test are now shellchecked by the same entry point that ships them.

Agent-TUI fidelity and family parity adds rounds 88–105 (2026-09-19). Real
Claude Code 2.1.278, Codex 0.155 and Kimi Code 0.36 sessions were recorded
through ember's emulator (which answered their queries live), then replayed
into ember and into libvte 0.76 as the reference, snapshot by snapshot across
startup, typing, slash menus, a 120x40→100x30→120x40 resize and a streamed
reply. Screen text matched libvte everywhere, so these rounds address what
the recordings and a line-by-line audit against frost showed was still wrong:
query answers, control handling and resize.

88. **Mode 2031 is a theme notification, not a keyboard mode** — Claude Code
    and neovim send `CSI ? 2031 h` to hear about light/dark flips; ember read
    it as Kitty "report all keys" and overrode the keyboard flags those apps
    had just pushed (frost fixed the same bug earlier). A flip of the theme's
    default background now sends `CSI ? 997 ; 1|2 n` to subscribers.
89. **DECRQM answers every implemented mode** — `CSI ? Ps $ p` answered only
    5522, so Claude Code's startup probes for 2026 (synchronized output) and
    1016 went unanswered. Private and ANSI (IRM) modes now report set/reset,
    and unmodelled modes report 0 rather than inviting an app to enable them.
90. **Colour queries report the theme** — OSC 10/11/12 and OSC 4 (0–15)
    answered hard-coded white/black, so Codex and Kimi picked palettes for the
    wrong background. The session manager pushes the active theme into every
    emulator; explicit OSC sets still win.
91. **Replies use the query's terminator** — a BEL-terminated OSC query now
    gets a BEL-terminated reply (xterm and VTE do this; Kimi queries with BEL),
    including OSC 52 and 5522 status replies.
92. **DSR 996 and DECXCPR** — `CSI ? 996 n` reports dark/light from the
    effective default background; `CSI ? 6 n` keeps its `?`.
93. **XTWINOPS 16t** — the cell size in pixels, which Claude Code requests
    for image layout, is reported from the same metrics as 14t.
94. **DECSCUSR uses xterm numbering** — 2 was drawn as an underline and 6 as
    a block, inverting neovim's normal/insert cursors.
95. **Shrinking a pane drops blank rows first** — a height shrink (a pane
    split, a window drag) evicted every row above the cursor into scrollback
    and jumped the prompt to the top even with blank rows below; like xterm,
    VTE and alacritty, blank rows below the cursor now go first.
96. **Stray C0 controls are ignored** — NUL, ENQ, CAN/SUB outside a sequence
    and 0x1c–0x1f printed U+FFFD; VT and FF now act as LF.
97. **Escape sequences are consumed whole** — NEL and DECALN are
    implemented, and an unknown `ESC [intermediates] final` (e.g. `ESC % G`,
    a stray `ESC \`) no longer prints its trailing bytes.
98. **Zero counts mean one** — CUU/CUD/CUF/CUB/CNL/CPL/IL/DL/ICH/DCH/ECH/SU/
    SD/CHT/CBT/REP with parameter 0 act as 1, as in xterm.
99. **DECCARA is not DECSTBM** — `CSI … $ r` no longer resets margins.
100. **Index and tab controls clear pending wrap** — RI, IND, NEL, CHT and
     CBT at the last column no longer leave the next glyph wrapping.
101. **1048 has its own save slot** — it no longer clobbers the cursor 1049
     restores.
102. **DECSTR soft reset** — `CSI ! p` restores margins, modes, SGR and the
     saved cursor.
103. **urxvt and UTF-8 mouse encodings** — 1015 and 1005 are encoded as
     requested instead of falling back to X10 bytes; 1006 keeps priority.
104. **The alternate screen restores the cursor shape** on exit.
105. **A Fix-menu provider pick survives an open Settings panel** — the
     panel's draft adopts the menu's choice unless the user changed it there,
     so Save no longer silently reverts it.
106. **LNM DECRQM is permanently reset** — `CSI 20 $ p` answers
     `CSI 20 ; 4 $ y` instead of unrecognised `0`, matching frost so probes
     that ask about line-feed/carriage-return coupling get a decisive reply.

107. **OSC 52 SET stays behind the write permission** — remote clipboard writes
     default off, but both the background pump and the per-frame path must
     consult `osc52_clipboard_write` before enqueueing a host write. A
     structural regression counts the two call sites inside that gate so a
     future refactor cannot apply PTY-authored clipboard data unconditionally
     again.

108. **OSC 5522 reads stay behind the read permission** — extended clipboard
     MIME reads default off with OSC 52, but both the background pump and the
     per-frame path previously called `service_osc5522_clipboard_requests`
     unconditionally. They now honor `osc52_clipboard_read`, answering EPERM
     when disabled, and a structural regression pins both gated call sites plus
     the read-disabled refusal path.

109. **OSC 52 GET stays behind the read permission** — OSC 52 clipboard queries
     default off with OSC 5522, but both paths previously dropped GET requests
     when read was disabled instead of answering with an empty refusal. They now
     mirror the 5522 EPERM/empty contract, and a structural regression pins both
     gated `service_osc52_clipboard_query` call sites plus the read-disabled
     refusal path.

110. **OSC 5522 ENOSYS without host clipboard** — when no clipboard backend is
     available, both OSC 5522 read paths answer ENOSYS instead of spawning a
     worker that can never succeed. A structural regression pins the ENOSYS
     refusal inside `service_osc5522_clipboard_requests` before any host access.

111. **OSC 52 rate budget without clipboard** — unavailable backends answer
     empty before the read rate limiter runs, so refused OSC 52 GETs no longer
     consume the per-window budget. A unit regression pins zero consumption
     across a full rate window of clipboard-unavailable queries.

112. **OSC 52 busy rate budget** — an in-flight host read refuses later GETs
     before the rate limiter runs, and a lost compare-exchange race refunds the
     slot, so busy refusals no longer consume the per-window budget. A unit
     regression pins zero consumption across a full rate window of busy queries.

113. **Collapsed-summary labels stop inside the card** — in a narrow pane the
     `▸ N output rows hidden — click to expand` label was clipped at
     `content_rect.right()`, the same edge the card's border stroke and rounded
     bottom corner sit on, so its last glyph was painted over the border. It
     now stops one cell short of that edge, mirroring its one-cell left indent,
     and is skipped when no cell fits. A unit regression pins the clip inside
     `block_card_geometry`'s rect less the thickest (2px) border.

114. **Evolve round-25 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `f2d2ce0` + jagent
     `a7474e9` after `between()` 76, Find continue bookmark-empty, and STAGE
     64 handoff sync. Manifests stay on published pins.

115. **Evolve round-27 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after STAGE 67
     classify `--` peel, daemonize flag-only `-a`/`-v`, leftover `s6-envdir`
     pin, and anvil/forge STAGE 67 docs (rounds 88 / 122). Round 26 already
     sat on the handoff tip. Manifests stay on published pins.

116. **Evolve round-28 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after STAGE 68
     (`gnome-session-inhibit`), fail-closed nest/transparency deepen, Find/
     organism polish (stale bookmark + error→Watch None), and anvil/forge
     STAGE 68 docs (rounds 92 / 126). Manifests stay on published pins.

117. **Evolve round-29 path-patch smoke** — `cargo test --lib -- workflows command_correction` (7) against local
     `jterm_core` `ee39a12` + jagent `543415b` after STAGE 70 (`uclampset`/
     `gamemoderun`), Guard*→Celebrate* None survey, and anvil/forge sticky/
     find polish (rounds 95–97 / 129–130). Manifests stay on published pins.

118. **Evolve round-30 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after
     gnome-session-inhibit STAGE arity edges, timeout/nice classify/jagent
     nest, and membership/DISPATCHES/CLASSIFY_FORMS len-70 lockstep. Round
     29 already sat on the handoff tip. Manifests stay on published pins.

119. **Evolve round-31 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after wave-26 PATH
     non-launcher leftover pins, anvil sticky whitespace (100) + forge
     file-tree permission/missing (134), and STAGE 70 docs already present.
     Manifests stay on published pins.

120. **Evolve round-33 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after busybox applet
     + pipe-to-bash nest deepenings for uclampset/gamemoderun/
     gnome-session-inhibit, CLASSIFY_FORMS set-equality with STAGE 70, and
     timeout/nice classify peels. Manifests stay on published pins.

121. **Evolve round-32 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` HEAD `68982a3` +
     jagent `9cd0211` (busybox/pipe nest + CLASSIFY/STAGE 70 set-eq; anvil
     101–104 / forge 135–138 pins). Manifests stay on published pins.

122. **Evolve round-34 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after ambient→
     vigil/celebrate None, PATH wave-27 identity/agent leftovers out of
     STAGE, and anvil 105–107 / forge 139–141 organism/find/history edges.
     Manifests stay on published pins.

123. **Evolve round-35 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after PATH wave-28
     systemd inspector leftovers out of STAGE, systemd-cat/inhibit busybox +
     timeout/nice nest deepenings, and prior waves. Manifests stay on
     published pins.

124. **Evolve round-36 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after ambient→
     hold/rest None, CelebrateBig fifteen/`between()` 91 UI lockstep, anvil
     111–116 / forge 145–150 sticky/find/organism edges, and PATH wave-28.
     Manifests stay on published pins.

125. **Evolve round-37 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after openvt STAGE 71
     + timeout/nice nest, Inspect/Sit→Unknown `between()` 93, anvil 117–121 /
     forge 151–155 sticky/find/organism edges, and prior waves. Manifests stay
     on published pins.

126. **Evolve round-38 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after STAGE 71
     busybox/DISPATCHES set-eq + openvt pipe nests, anvil 122–125 / forge
     156–160 sticky/find/cancel/notice + STAGE 71 tip docs, and
     Inspect/Sit→Unknown `between()` 93. Manifests stay on published pins.

127. **Evolve round-39 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after openvt/daemonize
     busybox applet + pipe-to-bash deepenings, DISPATCHES STAGE 71 set-eq
     beside CLASSIFY_FORMS, and prior waves. Manifests stay on published pins.

128. **Evolve round-40 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 129–130 /
     forge 164–166 sticky punct/thin/hair + find empty-query + notice
     catch-up beside STAGE 71 / between() 93 / prior waves. Manifests stay on
     published pins.

129. **Evolve round-41 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 131–132 /
     forge 167–169 sticky quad-space/RLI/FSI + find All empty+stale + notice
     catch-up beside STAGE 71 / between() 93 / prior waves. Manifests stay on
     published pins.

130. **Evolve round-43 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after PATH wave-31
     ctl/utility leftovers out of STAGE beside CLASSIFY/DISPATCHES lockstep
     at 71, anvil 133–136 / forge 170–174 Hangul/whitespace/Watch* pins, and
     prior waves. Manifests stay on published pins.

131. **Evolve round-42 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 137–140 /
     forge 175–179 Ogham sticky + All whitespace find + Guard/Celebrate
     Full-motion + notice catch-up beside STAGE 71 / between() 93 / prior
     waves (fills gap before round-43). Manifests stay on published pins.

132. **Evolve round-44 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 148–151 /
     forge 188–191 Idle/Rest Guard + hold→Watch + Failure→holds Full-motion
     beside anvil 141–147 / forge 180–187 hold/ambient/Watch/CrossBlock/Retry/
     FVS/NBSP pins, STAGE 71 / between() 93, and prior waves. Manifests stay
     on published pins.

133. **Evolve round-45 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 152–154 /
     forge 192–195 bidi sticky/find/notice + ambient disposition completeness
     beside anvil 148–151 / forge 188–191 Idle/Rest Guard pins, wave-32 PATH
     leftovers + aa-exec/socket-activate deepen, STAGE 71 / between() 93, and
     prior waves. Manifests stay on published pins.

134. **Evolve round-47 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 155–157 /
     forge 196–199 sticky VS/FVS4 + find marks + GlanceAside ambient beside
     anvil 152–154 / forge 192–195 bidi/ambient, STAGE 71 / between() 93, and
     prior waves. Manifests stay on published pins.

135. **Evolve round-49 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after PATH wave-33
     device/sysctl leftovers + setsid busybox/timeout/nice deepen beside anvil
     158–160 / forge 200–202 CrossBlock cancel + Celebrate survey, STAGE 71 /
     between() 93, and prior waves. Manifests stay on published pins.

136. **Evolve round-48 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 161–164 /
     forge 203–207 sticky FE02/nirugu + Hangul find + Watch* Unknown +
     near-wrap finished beside anvil 158–160 / forge 200–202, STAGE 71 /
     between() 93, and prior waves (fills gap before round-49). Manifests stay
     on published pins.

137. **Evolve round-50 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 171–174 /
     forge 215–219 sticky FE04/syllable + FE03 find + MAX-3 cancel +
     Celebrate→Unknown beside anvil 165–170 / forge 208–214, STAGE 71 /
     between() 93, and prior waves. Manifests stay on published pins.

138. **Evolve round-51 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` after anvil 175–178 /
     forge 220–224 sticky FE05/Manchu + FE04 find + MAX-4 cancel +
     Rest→Unknown beside anvil 171–174 / forge 215–219, STAGE 71 /
     between() 93, and prior waves. Manifests stay on published pins.

139. **Evolve round-52 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `a4d3b5d` + jagent
     `1c3d308` after anvil 179–183 / forge 225–230 sticky FE06/FE05/MAX-5/
     Celebrate-Rest/SitNear-Inspect beside prior waves (fills gap wave-34
     skipped). STAGE 71 / between() 93 held. Manifests stay on published pins.

140. **Evolve round-53 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `f530cfb` + jagent
     `e8272a4` after anvil 184–187 / forge 231–235 sticky FE07/birga + FE06
     find + MAX-6 cancel + GuardRecovery→Unknown beside prior waves. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

141. **Evolve round-54 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `f530cfb` + jagent
     `e8272a4` after wave-35 host/hw inventory leftovers + chrt/ionice STAGE
     deepen beside prior waves. STAGE 71 / between() 93 held. Manifests stay
     on published pins.

142. **Evolve round-55 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `f530cfb` + jagent
     `e8272a4` after anvil 188–191 / forge 236–240 sticky 1801 + FE07 find +
     MAX-7 cancel + GuardRecovery UI sync beside prior waves. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

143. **Evolve round-56 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `5fa0f0b` + jagent
     `2204f36` after anvil 192–195 / forge 241–245 sticky 1802 + 1801 find +
     MAX-8 cancel + Unknown→GuardRecovery beside prior waves. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

144. **Evolve round-58 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `8a8e607` + jagent
     `8825c4f` after anvil 196–199 / forge 246–250 sticky 1803 + 1802 find +
     MAX-9 cancel + Unknown→GuardCautious beside prior waves. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

145. **Evolve round-59 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `bbb361e` + jagent
     `cbbe241` after anvil 200–203 / forge 251–255 sticky 1804 + 1803 find +
     MAX-10 cancel + Unknown→GuardStuck beside prior waves. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

146. **Evolve round-60 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `d442073` + jagent
     `f85723f` after PATH wave-38 process-table monitor leftovers +
     softlimit/cgexec STAGE deepen beside sticky 1804/MAX-10 / round-59.
     STAGE 71 / between() 93 held. Manifests stay on published pins.

147. **Evolve round-61 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `bbb361e` + jagent
     `cbbe241` after anvil 200–203 / forge 251–255 sticky 1804 + 1803 find +
     MAX-10 cancel + Unknown→GuardStuck beside round-60 wave-38. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

148. **Evolve round-62 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `00fde9b` + jagent
     `49655f5` after anvil 204–207 / forge 256–260 sticky 1805 + 1804 find +
     MAX-11 cancel + Unknown→GuardFailure beside round-61. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

149. **Evolve round-63 path-patch smoke** — `cargo test --lib -- workflows
     command_correction` (7) against local `jterm_core` `cb3c8e6` + jagent
     `d05c9cf` after anvil 208–211 / forge 261–265 sticky FF1A + 1805 find +
     MAX-12 cancel + Unknown→Idle beside round-62. STAGE 71 /
     between() 93 held. Manifests stay on published pins.

150. **Click-to-caret waits for an unmoved release** — Ember was the last
     frontend still treating toolkit `clicked()` as “place the shell caret”.
     It now uses the shared `ClickTracker`: a plain left press arms the
     gesture, leaving the pressed cell turns it into a selection drag, and
     only a same-cell release synthesises arrows. Scrollbar, wheel, card
     chrome, modifiers, and mouse-reporting applications never arm it. A
     renderer reused on another PTY drops an in-flight gesture instead of
     delivering leftover arrows.

151. **Click-to-caret cancels on PointerGone** — leaving the window without a
     last pointer position used to keep the press armed, so a later release
     could still walk the caret. `PointerGone` and `WindowFocused(false)` now
     cancel the tracker like anvil's motion-leave.
152. **Kitty keyboard flags die at OSC 133 A** — a crashed Codex/Claude that
     pushed `CSI > 1 u` without popping no longer leaves the next jsh prompt
     encoding CSI-u / Shift+Enter-as-newline. The stack is forgotten when the
     shell reclaims the prompt, matching the family contract.
153. **DECSET 1004 reports CSI I / CSI O** — focus-event mode was stored and
     answered by DECRQM but never wrote the sequences vim/tmux/neovim wait
     for. Window focus changes emit them, and enabling 1004 while already
     focused reports CSI I immediately so a probe is not stuck until Alt-Tab.

154. **DECKPAM is a real keypad mode** — `ESC =` / `ESC >` and `CSI ? 66 h/l`
     now set and clear mode 66, DECRQM answers 1/2 instead of unrecognised 0,
     and DECSTR returns the keypad to numeric mode. Ember cannot yet tell a
     numpad Enter from the main Enter (egui collapses both), so encoding
     `\x1bOM` waits on a location-aware key event.

155. **Line-unit app-mouse wheel keeps remainder** — Line deltas used
     `.round()`, so three 0.4-line ticks never became a report. They now
     go through `jterm_core::wheel::WheelAccumulator` (point units still
     use the pixel accumulator). Switching the alt screen, closing mouse
     reporting, or landing on a synthetic row resets both remainders.

156. **BEL from an unfocused pane toasts** — a lone `\x07` is how Codex
     and Claude say "your turn". Ember dropped it. The parser now latches
     a pending bell; hidden tabs badge as unseen; an unfocused window
     posts the shared `notify::attention` toast, rate-limited per pane
     through `bell_should_notify`. OSC 9/777 BEL terminators are not bells.

157. **Finished-card truncation uses the family notice** — markdown and the
     command-detail pane said "output truncated" in Ember-only wording.
     Capture that stops at the byte budget now shows
     `Output text truncated` (and its tooltip) through
     `jterm_core::output_notice`, so restore/export gates match anvil/forge.
     Head-loss / both-ends variants wait on a dropped-front flag Ember
     does not yet record.

158. **Long-command toasts use the shared duration gate** — Ember still
     decides config/empty-command, but whether the measured duration and
     "user was watching" state fire a toast now goes through
     `jterm_core::notify::long_block_should_notify` so the line cannot
     drift from anvil/forge.

159. **Bottom-bar cwd opens Files** — the cwd segment is a click target.
     It shows the Files sidebar at the OSC 7 / process cwd, after switching
     the tree to the local endpoint. Abbreviated `~` labels are not used as
     paths; only an absolute report navigates.

160. **Find walks a byte budget** — overlay search already capped match
     count at 20_000 but still scanned an unbounded scrollback each frame.
     After 8 MiB of line text it now stops and reports truncated, so a
     rare needle in a huge buffer cannot freeze the UI.

161. **BEL badges the tab when the window is unfocused** — visible panes
     used to clear `unseen_output` every frame, so a ring in the current
     tab of a background window never left a dot. Unfocused windows and
     non-current panes now keep the unread mark, matching anvil.

162. **Point-unit app-mouse wheel keeps remainder in cell rows** — pixel
     deltas divided by line height with `as isize`, dropping sub-row
     fractions. They now share `WheelAccumulator` (separate from Line
     units) so three 0.4-row swipes report one notch.

163. **Alt-screen wheel is cursor keys (DECSET 1007)** — less/vim on the
     alternate screen with mouse reporting off used to eat the wheel.
     Mode 1007 now defaults on (xterm `alternateScroll`): wheel-up is
     CSI A / SS3 A, wheel-down CSI B / SS3 B, using DECCKM. Mouse
     reporting still owns the wheel; Shift leaves it with the host.
     DECRQM answers 1/2; DECSTR restores the default.

164. **CPR honours origin mode and a pending wrap** — `CSI 6 n` / DECXCPR
     always used the raw 0-based cell. With DECOM the row is relative to
     the top margin, and after writing the last column the report is one
     past the width so the client is not told it is still on that cell.

165. **HPR and VPR move like CUF and CUD** — `CSI a` / `CSI e` were dropped,
     so terminfo `hpr` / `vpr` never moved the cursor. They now share the
     CUF / CUD clamps, including the scrolling-region floor and ceiling,
     and clear a pending wrap the same way the named moves do.

166. **Rewritten OSC 9/777 toasts are dropped** — sanitising a notification
     field to U+FFFD used to still enqueue it, so a bidi override became a
     replacement-glyph toast in desktop chrome. Frost already refuses those;
     Ember now matches: only an unrewritten title and body reach notify-send.

167. **OSC 52 sets refuse spoofed clipboard text** — a decoded payload with
     bidi marks, replacement glyphs, or odd C0 (other than CR/LF/TAB) used
     to land on the host clipboard. Frost already gates this; Ember now
     rejects those sets and still accepts ordinary multiline text.

168. **OSC titles are sanitised at ingest** — window and icon titles stored
     the raw payload, so a BEL/ESC or bidi override sat in terminal state
     (tabs, title stack) until a later display filter. They now drop
     controls and replace visual spoofing with U+FFFD,      matching frost.

169. **History cwd and commands refuse U+FFFD** — a replacement glyph in a
     restored working directory or command is not visual spoofing by the
     core class, so it used to survive the picker and get replayed as a
     path/command the disk never had. Frost already drops those records'
     cwd (and the command); Ember now matches.

170. **Restored session cwds refuse spoofing and U+FFFD** — snapshot cwd
     only dropped on length or NUL, so a bidi override or replacement glyph
     became the PTY working directory after restart. Frost already blanks
     those; Ember now matches before spawn.

171. **Kitty graphics error replies strip spoofing** — APC error text dropped
     C0 but still echoed bidi overrides into the PTY. Frost rewrites those
     scalars to U+FFFD and caps the message; Ember now shares that bound.

172. **OSC 8 ids and U+FFFD URIs fail closed** — the shared opener already
     refuses bidi in the URL, but a replacement glyph in the path or a
     spoofed `id=` parameter still interned a clickable target. Those now
     close the current link instead of arming it.

173. **Files listings skip spoofed names** — remote `list` kept newline names
     and local `read_dir` kept lossy U+FFFD labels, so a click could send a
     different operand than the one shown. Controls, replacement glyphs, and
     visual spoofing are now skipped the way frost skips them.

174. **Typed text skips visual spoofing before the PTY** — egui Text and IME
     commits were written verbatim, so a bidi override or C0 in a compose
     could reach the child as keystrokes. They are now filtered the way frost
     skips spoofing in committed modifyOtherKeys text.

175. **Custom theme names refuse U+FFFD filenames** — the editor stored a
     spoofed or replacement-glyph name that core's validator does not catch.
     Drafts now drop path syntax and rewrite spoofing; save refuses U+FFFD
     so a theme file cannot be named with a replacement glyph.

176. **Find queries are bounded and spoof-safe** — the overlay field stored
     paste verbatim, so a control or bidi mark compiled against scrollback
     and sat in search history. Queries now drop controls, rewrite spoofing
     as U+FFFD, and truncate on a UTF-8 boundary like frost.

177. **Restored find history is sanitised** — `ui_history.json` could put a
     control or bidi query back into the overlay. Restore now uses the same
     bound as live typing and drops entries that sanitise to empty.

178. **Cross-block search queries refuse spoofing** — the picker bounded
     length but kept bidi and C0, so a paste compiled as regex against
     every block. Frost already rewrites those at ingest and returns
     `Unsafe` instead of a false empty result; Ember now matches.

179. **Find does not search a rewritten query** — overlay ingest rewrites
     spoofing to U+FFFD, then the engine still treated that glyph as a
     needle. Frost refuses those queries; Ember now reports the same error
     and returns no matches.

180. **Command palette queries are bounded and fail closed** — the overlay
     stored paste verbatim, so a bidi mark fuzzy-matched commands and an
     Ask-AI `?` request could carry spoofing into the review path. Queries
     now drop controls, rewrite spoofing, cap at the picker budget, and
     refuse rewritten Ask-AI requests.

181. **History picker queries are bounded and fail closed** — Ctrl+Shift+H
     stored paste verbatim, so a bidi mark fuzzy-matched commands and cwd
     labels. Queries now drop controls, rewrite spoofing, cap at the picker
     budget, and return no rows for a rewritten needle.

182. **Search-replace fields refuse spoofing** — Find/Replace stored paste
     verbatim, so a bidi find needle or replacement could copy spoofed text
     to the clipboard or type it into the PTY. Fields now drop controls,
     rewrite spoofing, and `apply` refuses rewritten find, replace, or
     output.

183. **HPB and VPB** — CSI `j` / CSI `k` were ignored, so ECMA-48 relative
     backs did not move the cursor. They now share CUB / CUU clamps
     (horizontal wrap-off, vertical margin).

184. **DECRQSS** — DCS `$q` was dropped, so vim and others that query
     DECSCUSR / DECSTBM got silence. Ember now replies `DCS 1 $ r … ST`
     for ` q` and `r`, and `DCS 0 $ r ST` for anything else.

185. **DECSCA** — CSI `"q` was ignored. The attribute now rides on the cell
     flags. This first pass incorrectly applied protection to ordinary
     ED/EL/ECH; round 196 corrects that scope to DECSED/DECSEL.

186. **DECRQSS DECSCA** — DCS `$q"q` was invalid even after CSI `"q` was
     honoured. Ember now reports `0"q` or `1"q` from the current protection
     attribute.

187. **DECSET 12** — ATT610 cursor-blink was unrecognised (`DECRQM 0`), so
     a host that probed then enabled blink thought the terminal ignored it.
     Mode 12 is now tracked and DECRQM reports set/reset.

188. **DECRQSS SGR** — DCS `$qm` was invalid, so a host that queried the
     current rendition heard silence. Ember now reports `0m` or the
     active flags and colors.

189. **New-file names refuse spoofing** — New File / Rename stored paste
     verbatim, so a bidi mark could become a filesystem name. Names now
     drop slashes and controls, rewrite spoofing, and validate fail-closed
     on a rewritten needle.

190. **Tab-rename drafts are bounded** — the live rename field stored paste
     verbatim, so a bidi mark sat in chrome until commit. Drafts now drop
     controls, rewrite spoofing, and cap at the persisted title budget.

191. **Status toasts are bounded** — `set_status` painted interpolated paths
     and errors verbatim over the terminal. Toasts now go through the same
     inline-display envelope as frost (controls dropped, spoofing rewritten,
     256-byte cap).

192. **Files notices are bounded** — scan-failure chrome interpolated paths
     and backend errors verbatim into the tree. Notices now drop controls,
     rewrite spoofing, and cap at 192 bytes.

193. **DECSET 1036 / 1034** — DECRQM answered unknown for metaSendsEscape and
     eightBitInput. 1036 now defaults on (xterm), 1034 stays reset (ember
     does not emit C1), and both report set/reset.

194. **Alt text prefixes ESC when 1036 is set** — DECRQM tracked
     metaSendsEscape but Alt+letter still typed a bare character. With 1036
     on (the default), a Text event while Alt is held now sends `ESC` then
     the glyph; CSI-u report-all-keys is left alone.

195. **DECRQSS DECSCL** — DCS `$q"p` was invalid. Ember now reports
     `65;1"p`, matching the VT220-class DA it already advertises.

196. **Correct selective erase and character protection** — ordinary ED/EL/ECH
     now erase protected cells, while DECSED/DECSEL (`CSI ? Ps J/K`, Ps 0–2)
     preserve them. SGR resets retain DECSCA, invalid DECSCA parameters leave
     it unchanged, and wide-character continuations inherit protection.
     Selective erase invalidates completed-output provenance only for erased
     spans and neither archives the retained screen nor deletes Kitty images.
     Unknown erase prefixes/intermediates are ignored. Nine regression tests
     cover erase ranges, background colors, state resets/restores, wide pairs,
     command provenance, alternate/synchronized screens and PTY fragmentation.

197. **Right-margin editing cancels deferred wrap** — ED/EL/ECH and ICH/DCH
     now clear the live Last Column Flag when they edit cells; HPB/VPB match
     CUB/CUU's wrap cancellation. This keeps the next glyph on its intended
     row and prevents a spurious scroll at the bottom margin. Selective
     erasure follows xterm's actual-run behavior, with erase-to-right cancelling
     wrap even on a protected-only tail. Unsupported ICH/DCH prefixes and
     intermediates are ignored; invalid erases and saved-line clearing leave
     wrap pending. Six regression tests cover ASCII/wide characters, main/alt
     screens, clamped counts/margins, cursor reports, protected-only erases,
     saved cursor state and PTY fragmentation.

198. **Command discovery** — the palette and shortcut help share six
     categories and Chinese command names. Category buttons preserve the
     search term, and a category prefix can narrow an ID search. Activating
     a focused category with Enter cannot run the highlighted command.

199. **History by run and directory** — the picker reads individual runs
     from a bounded, validated JSONL tail so earlier failures and commands
     from other directories remain searchable. Directory-tree filters compare
     path components. Grouping shows the latest matching run and its count.
     F5 refreshes the open view and F6 ranks groups by frequency. Repeated
     command and directory pairs share a fuzzy score within each edit.

200. **Find navigation and refresh** — jump to either end of the collected
     results or step between matching rows. Selection checks include the
     terminal identity and source revision. Repeated searches can skip
     complete groups of 64 immutable history rows with no matches while
     charging the original byte cost. Whole-word searches still inspect
     adjacent rows to account for soft wraps.

201. **Numbered Find results** — Alt+G and the Go to button open a bounded
     match-number field. The query and the number receive separate input
     even within one event batch. Confirmation rechecks the live result range,
     terminal, screen and query. Escape returns to the original search.

202. **Run count filters** — combine exact counts, inclusive ranges and
     minimums with existing history filters. Counts are computed per command
     and directory after filtering the eligible runs. Editing only the count
     reuses the existing groups and fuzzy scores.

203. **Palette performance and shortcut help** — a byte subsequence check
     skips impossible fuzzy matches before scoring. Help offers category
     buttons, a clear action, Chinese aliases and separate key labels that
     wrap between shortcuts.

204. **Quick Select subsets** — mark individual paths, links and other
     values across filter changes. Copy the visible marked values as lines
     or JSON in display order. A new snapshot retires old marks. An empty
     selection leaves the clipboard untouched.

205. **Keyboard and pointer controls** — Alt+M toggles the highlighted
     result and Alt+Enter copies the marked subset. Custom bindings take
     precedence. A checkbox and its adjacent copy target have separate
     accessible labels and focus follows keyboard navigation. Small windows
     group actions under Marks and Copy. Help lists the local shortcuts.

206. **Clipboard retries** — a failed Quick Select write preserves the
     filter and marks for a retry. A changed source pane still cancels the
     operation. A pending click on either marked-copy button cannot
     transfer to a new filter or a different marked set.

207. **Linux accessibility compatibility** — the five D-Bus adapters now use
     zbus 6.9.0. AT-SPI decodes Qt signals containing a single structure
     alongside standard and flat Qt arguments. Typed events and wrapper
     enums reject extra arguments and malformed structures consistently.

208. **Command outcomes** — press F7 in Command History to see commands
     that have both succeeded and failed in the same directory. Grouped
     results show the latest exit status and separate counts for successes
     and failures. Use `outcome:recovered` or `结果：再失败` to narrow the list
     by the most recent matching run. Counts respect the other filters and
     the loaded history window. Short windows prioritize the first result
     when the shortcut hint would crowd it out.

209. **History input** — an Enter press followed by an input method edit
     within the same gesture and frame cannot fill or copy a command.
     While the editor has a pending draft, F2, F3, F4, F6 and F7 leave the
     filters unchanged. F5 can still reload history in the focused window.

210. **Quick Select ranges** — use Alt+M on a starting row and Alt+Shift+M
     on the last row, or Shift-click the second checkbox. The starting
     checkbox determines whether to mark or unmark the visible range.
     Changing the filter retires the starting point but preserves marks.

211. **Filtered selection controls** — Invert and Clear visible preserve
     hidden marks. Clear all removes them too. Narrow layouts move controls
     into More or Marks. Shortcut help includes both common spellings of the
     range shortcut and respects user bindings.

212. **Quick Select focus** — an open menu closes when the window loses
     focus or the editor starts composing. An old pointer release cannot
     modify a different range after the filter or starting row changes.
     Enter on a menu item activates that item and returns to the filter.

213. **Quick Select after a resize** — when narrowing the terminal splits
     a word, Quick Select skips its logical line. Complete values ending at
     the new edge stay available. Each frame remembers which source rows
     were clipped, even after the application redraws those rows.

214. **Output history** — clipping follows a row into scrollback and
     through clear-screen snapshots. A command that finishes with clipped
     output records it as truncated. Complete captures made before the
     resize remain searchable in Quick Select. An intact history line can
     span multiple display rows. Quick Select joins them when the full
     line is visible and skips a partial line at either end of the view.

215. **Clipping notices** — the results footer and compact toolbar report
     skipped lines. Hover over the notice or use a screen reader for
     instructions. After the program redraws its output, press F5 to
     update the list.

216. **In-place terminal redraws** — a flag or emoji can replace a
     two-cell glyph without leaving part of an old line number on screen.
     The terminal preserves the original text across split reads and keeps
     adjacent wide glyphs intact.

217. **Quick Select paths** — local filenames and directory names keep
     meaningful emoji presentation selectors in the grid, command history
     and JSON copies. URL and artifact checks stay unchanged.

218. **Quick Select input** — pasting or committing `name:✈️.rs` with an
     input method preserves the filter. Misplaced selectors, invisible
     controls and truncated exclusions still block copying.

219. **Keycap redraws** — keep digits, hash and star keycaps aligned when
     they overwrite two-cell glyphs, even if a read ends after the ASCII
     base. A number wrapping onto a fresh row at the bottom margin keeps
     the same Chat view.

220. **Literal keycaps in Quick Select** — the star in `*️⃣` belongs to the
     filename. A separate `*` still works as a wildcard. The hash in `#️⃣`
     also stays part of the name when filtering by line or column. The
     result hint identifies the first keycap and counts any others.

221. **Keycap input** — Quick Select keeps a partially entered keycap
     across typing, paste and input method events. Completing the keycap
     or deleting its selector resumes filtering without replaying a
     shortcut pressed during the edit.

222. **Quick Select feedback** — normal and compact windows explain how
     to finish an incomplete keycap. The Refresh button and F5 follow the
     same rule as copying and marking while the query is incomplete.

223. **Terminal output** — Ember skips redundant width checks on batches
     of terminal control strings and on text that can only advance over
     cells without a wide glyph. The terminal parser still receives the
     original bytes and handles cancellation, scrolling and split reads.

224. **Soft wraps** — flags, keycaps and other characters that change
     width can now grow or shrink at the start of a wrapped row. A
     combining mark that belongs to the last cell stays on its original
     row, even at the bottom of the screen.

225. **Accessible search** — Quick Select and the other search fields
     expose the original characters to screen readers when a font groups
     several characters into a glyph cluster. Selection offsets and text
     bounds follow the same layout as the visible editor.

226. **Switch Tab** — Enter opens the result focused with Tab. Moving
     with the arrow keys and confirming in the same input batch uses the
     new selection. Reordering the list cancels a pending confirmation.

227. **Command history** — the compact window uses a shorter directory
     button label so large text leaves room for the first result. Its
     accessible name remains “Copy directory”.

228. **Native Vim checks** — the GUI fixture can read both full render
     frames and metadata stored separately from row updates. It still
     checks the rendered colors and fails on truncated full frames.

229. **Preview refresh** — incomplete CSV and JSON writes leave the
     last rendered page and selection in place. Opening a malformed
     notebook as a document no longer shows serialized cell outputs.

230. **Excel pagination** — internal gaps keep their row positions
     across column groups. Formatting alone at the end of the sheet
     no longer creates extra pages.

231. **Switch Tab** — input method activation or deactivation before
     the shortcut no longer blocks it. A Ctrl+Alt binding leaves paired
     AltGr text with the current editor.

232. **JVide tabs** — compact titles retain the complete trailing
     number when it fits alongside the status and file extension.

233. **Preview navigation** — Ctrl+F and Ctrl+G select the existing
     query or line number. Repeated F3 and Shift+F3 steps keep their
     order. Changing pages resets the active match and keeps the query.
     Reopening a file clears uncommitted input method drafts.

234. **Whole-word search** — overlapping phrases reuse matching
     prefixes when a word boundary fails. Match highlights keep their
     original UTF-8 offsets even when letters fold to different lengths.

235. **Switch Tab** — lowercase searches such as “öfn” can find
     “Öffnen”. Confirmation checks the same title and state filters.

236. **CSV previews** — a leading Excel separator declaration can
     select a comma, semicolon, tab or vertical bar. The next record
     becomes the header when it has multiple fields in that format.

237. **Switch Tab** — search titles with either composed or decomposed
     accents. Canonically equivalent tabs remain individually selectable.

238. **Quick Select** — filename, directory and text filters recognize
     equivalent Unicode spellings. Marks and clipboard exports keep the
     original paths, including line and column numbers when requested.

239. **Command history** — lowercase fuzzy queries find non-ASCII
     capitals. Adding a combining mark to the query refreshes the
     candidate list without merging distinct commands or directories.

240. **JSON previews** — keep original number tokens, repeated keys and
     string escapes. JSON Lines recognizes CR, LF and CRLF within one
     file. Large gaps between fields can shrink to fit the preview.

241. **Command history** — cache up to 256 KiB of changed Unicode search
     text per picker. Skip impossible suffixes and isolate scores that
     could otherwise depend on the preceding row.

242. **Switch Tab and history** — uppercase letters in any script now
     trigger case-sensitive fuzzy matching. Switch Tab still prioritizes
     a whole title that differs only in case.

243. **Quick Select** — host, port and extension filters recognize attached
     combining marks in Hindi and Thai. Invalid exclusions disable copying.
     Installed Noto Sans Devanagari, Bengali and Thai faces can supply
     missing glyphs in pickers and terminal text.

244. **Workflow picker** — quote tags containing commas or spaces, combine
     them with other filters and match equivalent Unicode spellings.
     Parameter names retain their exact case.

245. **Workbook previews** — skip leading empty ODS rows, preserve rich
     text and list content, and keep comments and Excel phonetic guides
     separate from the displayed cell value.

246. **Linux desktop** — use zbus 6.11.0 for accessibility and desktop
     preferences. Verify the adapter manifests alongside the lockfile.

247. **Command history** — narrow the text scored for repeated characters
     while retaining word boundaries. During a query, reuse the last short
     scoring window when the same text and pattern recur.

248. **Quick Select** — parent and subtree filters accept shell-escaped
     spaces in Unix paths. Directory filters distinguish a UNC server
     from its share and preserve leading spaces in drive-rooted and UNC paths.

249. **Workbook previews** — follow Excel worksheet and string-table
     relationships even for custom filenames. Count ODS row groups
     without duplicating embedded tables.
