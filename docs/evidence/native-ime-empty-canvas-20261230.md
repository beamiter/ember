# Native preedit empty-canvas failure evidence (2026-12-30)

Exact source: e7edbd41ca4fa8a7bddb500a56be33f350120f3e.
CI 52714959228, job 163146152997, artifact 18228838015
(ZIP SHA256 e230c5ec828f47e844dc50f3e8b32557160e17077f2a75c52ceaa34ce6df2d65).
The block-to-chat Settings transition reached its post-challenge capture.
The collector independently reported zero bytes and passed, and the
observer recorded context-abandoned. The required canvas OCR PSM6 was
empty; the transition failed, and the fresh composition cycle did not run.
This is not evidence of a completed IME acceptance or of a phone-renderer
regression.

Offline observation of the exact stored immutable images, using the
same source's glass geometry/paint recognizer and the recorded 14pt,
20px line-height observation contract:

| Phase | Header selection | Registered preedit planes |
| --- | --- | ---: |
| before | block | 0 |
| active preedit | block | 1 |
| cancelled | chat | 0 |
| after challenge | chat | 0 |

All four recorded before/after tree identities and rectangles agreed.
The active chip was at (362,238), 185×18 pixels; its registered text
region was 171×18. The failed post-challenge PNG SHA256 is
7a4df0c3114d1a3395fcda9ffea449be5f4653192b3570ae9c56680cc098210e;
the captured native canvas RGB digest was
49d42a54ae04d516a9ad7ad5c41807c1e98ac3a3ef4ea20a669f8971246e63a0.
Local Tesseract 5.5.0 PSM6 also yielded no words on the original
662×774 canvas crop. The saved screenshot visibly has sparse text and
wallpaper. Recognition can fail even though some native pixels are
present. No demonstrated causal link to the remote screen projection.

The failure-only diagnostic records selected-header and independently
registered chip geometry, capped at four plane metadata records, plus
crop/image/RGB digests. No extra capture, input, refocus, or changed
deadline. No synthetic OCR words. The existing nonempty-canvas OCR
gate still raises the original error, regardless of diagnostics.
Offline replay of the immutable failure reproduced the original error
and recorded chat / zero registered planes; config was reconstructed
from the recorded observation contract, not the original config file.
This is passive analysis of stored native captures, not a new compositor,
IME, fresh-context, or physical keyboard run.

The three local failure-path contracts passed, along with the existing
35 visual, 29 preedit-switch and eight chip-witness tests. The new
contracts are also scheduled in the native CI workflow.
