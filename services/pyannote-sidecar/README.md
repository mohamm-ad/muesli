# pyannote-sidecar

This directory reserves the optional local diarization service boundary.

The sidecar is intentionally kept outside the Rust workspace so local diarization can evolve without
forcing Python dependencies into every contributor workflow. The Rust side should treat the sidecar as a
stable JSON interface that accepts:

- audio reference
- optional seed transcript
- diarization tuning settings

and returns:

- speaker-labeled transcript segments
- confidence values
- provider provenance metadata

Muesli does not currently install or bundle this sidecar. If a config points at
`/usr/local/bin/pyannote-sidecar` or another runtime command, that executable must already be
installed separately and must implement the JSON stdin/stdout contract described above.
