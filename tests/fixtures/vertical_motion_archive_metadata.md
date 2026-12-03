# Vertical callback archive metadata expectations

The sealed `vertical_motion_archive_metadata.json` qualifies the unchanged
pre-extraction callback golden against shared core revision
`c07364bc8c5904ccc23c60576216797507b33258`. The original golden remains byte-for-byte
unchanged, with SHA256
`4012a7af5a2820cbbfb26f25cd1d9668b2c190fbfb90615d4cb9e1baeaca68b9`.

A complete corpus comparison found 3,557 differing callback cases and no other
changed lanes. Each difference consisted exclusively of an archive flag field
inserted into an archived row's Debug representation. There are 726 unique
expectation records. Occurrences across all affected cases are:

| Exact flags | Occurrences | Current engine meaning |
| --- | ---: | --- |
| 32 | 4,581 | Unproven wrapped edge |
| 48 | 10 | Unproven wrapped edge plus ASCII hint |
| 49 | 8 | Unproven wrapped edge, ASCII hint and synthetic margin gap |
| 64 | 1,192 | Resized reference boundary |
| 96 | 6 | Unproven wrapped edge plus resized reference boundary |

These bits are semantic reference metadata, not disposable defaults. See
`jterm_engine/src/grid.rs`: `ARCHIVE_UNPROVEN_WRAP_EDGE`,
`ARCHIVE_UNCERTAIN_REFERENCE`, `archive_row_with_policy`,
`has_uncertain_reference_boundary`, and `set_synthetic_margin_gap`. Engine tests
`retained_reference_normalization` and `alternate_height_gravity` independently
exercise this metadata. The reviewed engine grid source SHA256 is
`a2f331be73c52d7d15275fcbd631c67e08cbf98cba8159f67f8a246b796e03b1`.

The test verifies the corpus digest, original callback digest, case identity,
UTF-8 byte boundary and field position before adding each exact expected flag.
It does not remove fields from the live trace or change captured row bytes,
identities, callback order, geometry, state lanes, or the existing independently
modeled rejected-margin expectations. The negative guard rejects unbound byte
changes, unknown flags, invalid positions and duplicate insertions.

Future changes must be reviewed against the engine contract. Do not regenerate
this corpus simply to accept a failing test; inspect all new differences first.
