# Health, lyrics and waveform refresh

Approved direction: clean dashboard, not compact tables or large song cards.

## Health
All, Synced, Plain, Missing and Suspicious cards select exactly their named status; All includes every song. Selection returns to the songs tab even from repair history. Search combines with status and searches title, artist and album. Secondary Wrong Song, Timing Offset and Length filters remain available. Cards show persistent selection. Rows are spacious and theme-aware, with status, useful detail and repair/inspection action. Synced inspection reads existing lyrics without searching providers or offering repair. Empty states distinguish no library, no matching search and an empty category. Safe repairs retain preview and backup safeguards.

Implementation preserves core repair-summary semantics and builds complete display rows separately using a shared selector for display and inspection.

## Lyrics
Remove the offset toolbar only from the lyrics sidebar. Retain Now Playing controls and shortcuts. Scroll the entire lyric group as one animated unit, with stable row geometry and gentle text/color emphasis. Manual scrolling remains immediate and clicking a line seeks. Preserve word synchronization and edge fades.

## Waveform
Use real whole-track loudness data, a peak/RMS blend to retain transients and dynamics, finer display resolution, symmetric rounded bars, clear played/unplayed contrast and a pixel-aligned playhead. Share rendering between PlayerBar and NowPlayingView. Decode off the UI thread, preserve bounded memory and caching, invalidate old waveform cache format when extraction changes. Do not display invented audio detail while loading or on decode failure.

## Verification and delivery
Run focused filter/audio tests, the existing headless suite and visual snapshots on pixvault-vm via SSH. Cross-build Windows release and copy to the Desktop only after successful verification. Restart the app for physical testing. No new dependencies, cloud provisioning, VM shutdown or unrelated commits.
