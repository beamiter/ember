# Local file preview

In **Files**, right-click a single file in the local tree and choose **Preview file**. The inspector reads its exact filename. A primary single-click on a detected file path in host-owned primary-screen terminal output opens a candidate with the absolute local path and any source-location fallback. Choose **Preview local file** to start the read. The terminal also supports Ctrl + primary click on file paths, and web links use Ctrl + primary click. Alternate-screen applications and foreground applications that own the mouse keep their ordinary clicks.

The base directory comes from the originating local PTY foreground process at pointer press. Known SSH and non-interactive sessions cannot open candidates with a plain click. Plain preview requires the same reference at release and waits through the double-click interval to preserve text selection. Dragging or changing sessions cancels activation. A preview is shown only for its originating session. File reads and image decoding use one worker.

The preview uses the existing Inspector, including its compact drawer.
**Go to line** highlights a one-based source line. **Copy text** copies the
source without line numbers, **Copy line** copies the highlighted source line
without its line break, and **Copy path** copies the displayed path. **Find**
marks literal occurrences, including multiple matches on one line. **Prev** and
**Next** wrap through matches and reveal the active occurrence horizontally.
**Match case** is on by default. The preview indexes the first 4,096 matches
and adds a plus sign to the count when more exist. **Reload** reads the resolved
path and keeps the last preview usable during the read and after a failure.
Images show pixel dimensions and offer **Fit image** and preset zoom levels
from 25% to 400%. At 100%, a source pixel maps to a display pixel.

Supported content and paths:

- Existing absolute, `./`, `../`, `~/` references and bare source references such as `src/App.tsx:12:3`, `README.md`, `PHOTO.PNG`, and `目录/报告.TSX:4:2`. Bare candidates accept Unicode letters, numbers and combining marks with known ASCII extensions matched without case sensitivity; spelling is preserved without normalization. Unsupported suffixes are not truncated into another filename. Detection maps logical text spans back to wide terminal cells and wrapped rows. The existing grid stores one codepoint per cell: it NFC-composes supported combining sequences and can discard uncomposable marks. Therefore decomposed on-disk filenames are not guaranteed to survive terminal rendering byte-for-byte; this change does not claim to fix that grid limitation.
- UTF-8 text including TSX, Markdown, HTML and SVG is displayed as inert selectable source. No JavaScript, shell, HTML/webview, Markdown commands, external opener or remote fetch is invoked.
- PNG, JPEG and static WebP raster previews identified by content signatures, not file extensions. Animated WebP, Markdown rendering, syntax highlighting, exact column highlighting, OSC 8 file URIs and quoted filenames containing spaces are not implemented in this slice.
- Exact filenames win over `:line[:column]` suffix interpretation. Suffix fallback is allowed only on NotFound. A parsed line suffix scrolls to and highlights the numbered line after loading. Out-of-range lines show an explicit notice instead of silently clamping. Column metadata is displayed, not interpreted as a byte or glyph offset. Literal colon filenames do not trigger a jump.
- Files must be regular files. Final symlinks are rejected; parent directory symlinks may resolve normally. On Linux an inert `O_PATH` handle is checked before reopening that held inode through `/proc/self/fd`, avoiding a device-open side effect and path replacement retargeting. Other platforms precheck the path and validate the read descriptor, but do not provide the same race-proof device-open guarantee. This is explicit local file selection, not a project-directory sandbox.
- Text is capped at 1 MiB and encoded raster data at 8 MiB. All raster dimensions are checked before pixel decoding: each side at most 4096 and at most 4M pixels. WebP additionally validates chunk sizes, inner VP8/VP8L dimensions against its extended canvas, and rejects animation/multiple images before codec entry. The decoder is configured with a 64 MiB allocation budget after reserving decoded output bytes; image codec support for allocation limits is best-effort, **not a hard process RSS or CPU-time bound**. RGBA and GUI texture conversion add their own bounded storage. Binary and unsafe control characters are rejected. Reads detect files growing past the budget.

Text rows are virtualized: only the viewport rows are laid out; a new file gets a fresh scroll identity. Returning from another tab does not replay the initial seek.

Validation: loader and parser unit tests, exact-name/fallback and no-read-before-confirmation tests, detector regression, full production binary compile, and headless production egui frames covering a confirmation click with a real file worker, a Close click, hidden-session isolation, and line 1500 of a 2000-line source. Raster tests additionally cover JPEG, transparent lossless and lossy/extended WebP, malformed signatures, oversized headers/encoded files, hidden inner dimensions and animated containers. These use synthetic egui events, not a desktop input stack. These are not evidence of actual Codex CLI native GUI acceptance or five-terminal rollout.

Unicode detection validation additionally covers bare CJK paths, decomposed combining marks in string input, uppercase extensions, line/column suffixes, URL priority, application mouse ownership, and parsed wide-cell wrapped spans. String-detector coverage is not proof of combining-grapheme preservation or a native Ctrl-click desktop acceptance run.

Punctuation is not guessed away from explicit `/`, `./`, `../` or `~/` path tokens. For example `./README.md.` means the literal filename ending in a period; it never falls back to `./README.md`, even when only the latter exists. The same rule applies to captured question marks, commas, semicolons and colons. Bare `README.md.` and `README.md。` remain ambiguous and are not activated; `README.md.bak` is not truncated. Put prose punctuation outside a quoted/backticked exact path (for example `` `./README.md`. ``). This is a conservative target-identity fix, not automatic sentence punctuation recognition. URL punctuation rules remain unchanged. Tests cover distinct real files, missing literal targets, and physical wide-cell spans; they are not native desktop Ctrl-click acceptance.
