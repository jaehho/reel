# reel

**Retired on 2026-12-09** (#104). Camera cards now go through ashore, a separate card-offload app, and trips are reviewed and edited in Kdenlive.

A desktop app for managing trip footage from DJI / GoPro / iPhone cards: ingest
into per-trip workspaces, review and mark, cut, and push to a shared cloud.
Successor to the `reel` shell script (`bin/.local/bin/reel`), which stays usable
during the port.

## Install

Arch (AUR):

```sh
paru -S reel-git
```

Puts `reel` on `PATH` and adds a launcher entry.

From a checkout, into `~/.local`, with no root and no package:

```sh
make install
```

This is how reel runs on the author's machine and what contributors use. The launcher runs the checkout's last release build and rebuilds the tree in the background, so edits arrive on the next launch; `make build` rebuilds by hand, and `REEL_NO_REBUILD=1` skips the background rebuild for a script that calls `reel` often. The first launch has no build yet and builds before it opens. A failed build never replaces a running binary; its output is in `~/.local/state/reel-live.log`. `make uninstall` removes the launcher, its desktop entry and the icons; footage, config and logs stay.

## Run it (from source)

```sh
make run      # launch the app (debug) on your real library and cards — needs only cargo (UI is embedded)
make dev      # a separate reel to try changes on, its window in a browser
make test     # headless engine and app tests
make dump     # print what the engine sees right now (trips + inserted card)
make logs     # follow the app log
make errors   # just the warnings and errors from it
make build    # optimized release binary -> target/release/reel
make lint     # clippy with warnings as errors, then cargo fmt --check
make package  # the Arch package of the pushed main, into packaging/
make help     # every target
```

### Trying a change without touching your footage

`make dev` (`scripts/dev up`) builds the tree and starts a second reel with its own home, library, state, cache, card and cloud folders under `~/.cache/reel-dev/gui`, an rclone config with no remotes, and a private session bus that starts nothing installed, so it can't reach your library, ledger, cards, cloud or desktop. Its window runs on a Broadway display served on 127.0.0.1 rather than on your desktop: open the address it prints (`scripts/dev url`, `http://127.0.0.1:8097/`) in a browser to use it. `scripts/dev seed` puts a fake card in it, two sessions of stand-in clips with the first already imported into `bali` and shared to the dev cloud (`--unproven` drops their hashes, as for clips imported before imports hashed; `--archived` archives `bali`; `REEL_SEED_MB` sets the clips' size, and with ffmpeg installed each clip opens on a second of test pattern, so covers and posters show). `scripts/dev snap out.png` saves the window as a picture through headless Chrome, which gets folders of its own and no session bus. `make dev-down` stops it and `scripts/dev reset` deletes its folder. `REEL_DEV` or `REEL_DEV_NAME` picks another folder, `REEL_DEV_DISPLAY` another display, and `REEL_SRC` runs another checkout; `scripts/dev` with no command lists it all.

### When something goes wrong

reel writes JSONL to `<XDG_STATE_HOME>/reel/log/reel.jsonl` (usually `~/.local/state/reel/log/`) — UI and engine to the same file, in order, so a misbehaving window leaves a trace rather than needing a reproduction. Each line carries the `pid` of the process that wrote it, so two reels running at once can be told apart. It rotates at 2 MiB and keeps one previous generation. reel logs "reel started" and how it ended: "reel exiting", after "reel got SIGTERM" (or SIGHUP, SIGINT) when a signal asked it to quit; "exit() called outside its event loop" when a library ended it, as GTK does on losing a Broadway or X display; or GDK's "Lost connection to Wayland compositor.", after which GDK ends reel at once, as when Hyprland restarts or crashes. A start with none of these after it was a kill no program can catch (SIGKILL, the OOM killer) or a crash. `make errors` is the fast way in; a bug report is far more useful with those lines attached.

No npm or tauri-cli needed — the static frontend is embedded at compile time, so
a plain `cargo build` produces the shipping binary too (the AUR recipe in
`packaging/` builds exactly this way).

## Layout

A Cargo workspace (same shape as `hypr-tools`):

- **`crates/reel-core/`** — the engine. Pure Rust, **no GUI dependency**, so it's
  unit-tested headlessly (`cargo test -p reel-core`). All footage logic lives
  here: card/session survey, the content-id dedup ledger, trip discovery/state,
  and (as they're built) import, cut, cloud sync, wipe.
- **`src-tauri/`** — thin Tauri v2 command layer over the engine.
- **`ui/`** — vanilla HTML/CSS/JS dashboard, no bundler.

The engine honours the same env knobs as the script (`REEL_LIB`, `REEL_REMOTE`,
`REEL_USER`, `REEL_SESSION_GAP`, `DJI_SD`/`GOPRO_SD`); see
`crates/reel-core/src/config.rs`. `REEL_REMOTE` (default `nextcloud:Reels`) is the cloud folder that holds every trip. While it holds none of the trips this computer shared or synced there (a folder that isn't there holds none; while trips this computer synced list footage of yours, one of them must be there with a file in your folder, asked of up to three; a trip a queued rename or delete still has to reach isn't asked), Sync and Share write nothing to the cloud and say so, and Rename and Move leave their cloud moves queued, so that nothing writes under the wrong folder; before anything was shared any folder will do, and the first Share makes it.

## Roadmap

- [x] **0 — Foundation**: workspace, engine read-side (scan/sessions/trips/ledger)
  with tests, Library dashboard (trips + inserted card's sessions).
- [x] **1 — Review/Player**: a full-screen player skims each trip's clips
  (playing the camera's native `.LRF`/`.LRV` proxy, a cached 720p proxy, or the
  master — building one with ffmpeg on the fly when a master won't decode), with
  a timeline, filmstrip, and `i`/`o`/`h`/`u`/`e`/`x` keys. Marks key on the
  master and persist to `marks.tsv` byte-compatibly, so `reel cut` reads them
  unchanged. Clips stream from a loopback HTTP server with byte-range/seek —
  WebKitGTK's media backend can't load a custom URI scheme (WebKit bug 146351).
  The same player also **previews an inserted card** read-only — click a card
  session's contact strip to skim its clips (straight off the card, proxies
  cached by content id) before deciding to import. A photo stays on screen five
  seconds, with a bar along its foot, then the player moves on as it does when a
  clip ends, so a run of photos plays as a slideshow; `space` or a click pauses
  and resumes it, and zooming in pauses it. A HEIC, HEIF or DNG photo, which
  WebKitGTK can't decode, is shown through a JPEG made the first time it comes
  up and kept with the trip's video proxies. For a DNG that is the preview the
  camera embedded in it (LibRaw's `simple_dcraw -e`), the camera's own colours:
  ffmpeg can't read a DJI drone's tiled DNG and renders others dark. A DJI
  drone's preview is 960×720, so zooming in on one shows no more detail. A HEIC,
  a HEIF, or a DNG with no preview goes through ffmpeg, and so does a DNG whose
  preview is only a thumbnail, shorter than a video's 720 px proxy and than the
  photo, unless ffmpeg can't read it either. Each proxy records its master's
  size and file time beside it (`<proxy>.src`) and is made again when either
  changes, as after an edit saved over the master or a file copied over it with
  an older time kept (`cp -p`, `rsync -a`); a clip's poster, in Review, on its
  trip's card and as kept by Archive, likewise stops using its ledger id once
  the file's size differs from the one that id was made from. **Copy again** drops the proxy made from the copy it mends, and a proxy whose build began before Copy again or a delete removed it is thrown away rather than saved. A DNG proxy
  made before reel recorded these is made again once, since it was ffmpeg's dark
  rendering; other proxies from then stay while no older than their masters.
  A proxy is named by its master's path in the trip, extension included, so
  `C0001.MP4` and `C0001.MOV` in one folder have one each; one cached under the
  older name without the extension goes to the clip it was made from, by its
  record, or, made before records were kept, to the only video of that name in
  its folder.
  A DNG preview stored already turned, with no orientation of its own, is
  unchecked and could show turned twice.
- [x] **2 — Cut**: marked ranges → `clips/`, lossless (one ffmpeg stream-copy per
  mark, `-ss/-to` before `-i`, primary v+a only), with live per-clip progress on
  the trip card. Re-runnable: `clips/` is brought in line with the marks as they
  are now. A clip whose mark hasn't changed is left untouched, a trimmed mark is
  cut again, a relabelled or renumbered one has its clip renamed, and a clip no
  mark asks for is removed (the toast says how many). Only a clip Cut itself made
  can go or be cut over, and only while it is still as Cut left it
  (`clips/.manifest` keeps each clip's mark, size and mtime), only while its
  master is still on disk, and only after a run where nothing failed. Cuts
  carried in from a pruned duplicate, files you put there, the finished cuts of a
  deleted master, and clips you have since re-encoded or graded in place are
  never touched; one sitting at a name a mark wants is counted in the toast as
  left alone, and deleting it lets the next Cut make it afresh. That includes
  clips left by versions before the manifest.
  **Edit** is the other way out: the trip's marks become one `.kdenlive`
  timeline against the masters, launched detached. Cut writes standalone files;
  Edit is where you go to work.
- [x] **3 — Import + session picker + cloud**: card→workspace copy + ledger write, then rclone push/verify to the shared cloud. Import is session-scoped with live progress, dedup, and capture-time preserved; **Share** uploads your masters, verifies them with `rclone check`, and only then records `share=shared` — so a trip reads ✓ Shared and its card sessions turn safe-to-clear on proof, never before. Import never writes over a file: a different clip under a name the trip already holds (a reformatted card restarting at `GX010001.MP4`, two cards from one camera, two DCIM folders) is saved as `GX010001-2.MP4`, then `-3`, and so on, as photo importers name duplicates, and the ledger records that name. **Move** and **merge** name a clip the same way when the destination trip already holds its name, and say so. A name counts as held when a file has it, or when the ledger, the trip's last synced baseline or its cached cloud listing gives it to another clip of the trip, as for an archived one, so no clip that import, Move or merge brings into a trip takes a name whose cloud copy those records know, and Share does not push it over that copy. **Share, Move and merge never replace a file in the cloud** (`rclone copy --immutable`, `rclone moveto --immutable`). When the cloud already holds a different file under one of your clips' names, as after a lost state folder or for a trip shared from another computer, Share stops, names the file and replaces nothing, since that file may be another clip's only copy; a file whose bytes rclone found the same by hash, only its time differing, doesn't stop it. A Move or merge onto such a name moves the clip locally and leaves its cloud move queued, where it stays until the name is cleared. Give your clip the next number that neither the trip nor the cloud holds: rename the file (`GX010001.MP4` to `GX010001-2.MP4`), its row in `~/.local/state/reel/imported.tsv` (the fifth column) and its path in the trip's `marks.tsv` if it has marks, then Share. When this computer shared that file itself and you mended your copy with **Copy again**, Share says so instead: the cloud's file is the bad copy, so delete it with the `rclone deletefile` command the message gives, and Share again. When your file isn't the clip its row in `imported.tsv` records and the cloud's file under that name is, Share says that instead. Your file is then another clip or a damaged copy of that one: if the card reclaim offers **Copy again** for the clip, use it; otherwise the row belongs to the cloud's clip, so rename only your file (and its path in `marks.tsv`), not the row, then Share. **Two clips recorded on one file:** an import from before numbered names, or a Move from before they reached Move, could copy a clip over another of the same name and leave two ledger rows on one file. Share then stops, naming the file and the content id of the clip the file doesn't hold, because pushing the file would replace that clip's cloud copy. Archive and the card reclaim refuse and say not to Share, and Move and merge refuse the file, since moving it would carry the wrong clip's row onto it and leave one row per file, which Share could no longer tell apart from a mended trip. If that clip's card still holds it, delete the clip's row from `~/.local/state/reel/imported.tsv` (the line that starts with its content id), then import the card: the clip lands as `-2`. Importing the card without deleting the row skips the clip, since the trip still records its content id. If the trip was shared before the clip was lost, the cloud's file under that name is still the lost clip, and Share won't replace it: before that import, move it in the cloud to the name the import will give the clip (`rclone moveto <remote>/<trip>/<folder>/GX010001.MP4 <remote>/<trip>/<folder>/GX010001-2.MP4`). If the card was cleared, the cloud copy is the clip's only one: move it to the next free number in the cloud as above, copy it down beside the file under that name (`rclone copyto <remote>/<trip>/<folder>/GX010001-2.MP4 <library>/<trip>/<folder>/GX010001-2.MP4`), change that clip's row to the new name (its fifth column), then Share.
- [x] **4 — Space**: reclaim the card (delete masters that are verified-imported **and** cloud-confirmed, per session or whole-card) and **archive** a trip (free its local raw once every master is in the cloud, keeping clips/marks). Before it frees anything, archive keeps a poster of each clip, a friend's included, so an archived trip's cover opens its footage as those pictures, by day, with **Restore** to bring it back down. Both gate a live cloud check behind an explicit confirm; card deletes are guarded to card paths, and archive re-verifies before freeing the only local copies. Verified-imported means the bytes: import hashes each clip with BLAKE3 as it comes off the card, syncs the copy to disk and reads it back to the same hash before the ledger records it, and a reclaim re-hashes the local copy against that record. A clip imported before hashing has its card file and local copy compared whole the first time a reclaim considers it, and stays on the card if they differ. The reclaim dialog names every clip whose library copy differs from the card; when the card file still holds the bytes its import recorded, **Copy again** replaces the library copy with it. Hashing takes seconds a clip, so the dialog's Matching stage shows the clip, clips done, bytes, rate and time left; the Reading stage before it, which reads a little of each card file, shows files done, files a second and time left. The card panel reads a session **✓ Safe to clear** only when its trips are in the cloud and every clip's ledger row records a hash; a shared session with clips imported before hashing reads **Clear checks copies first** until a reclaim has compared them. The card is read once, at import: the proof is that the library holds what that read returned, so a reader that returned wrong bytes without an error would go unnoticed.
- [x] **5 — Packaging**: `reel-git` on the AUR (plain `cargo build` — the frontend
  embeds, so no tauri-cli/npm), a `.desktop` launcher + icons. Recipe and
  publish/update flow in `packaging/`.
- [x] **6 — Organize**: fix footage in the wrong trip and clear what you don't
  want, without breaking the dedup ledger or the cloud. **Move** clips between
  trips (in the player with `m`, or a multi-select **organize board** you drag onto
  a destination), **rename**/**merge** trips, and **permanently delete** clips or a
  whole trip — locally *and* from the cloud for your own footage, **tombstoned** so a
  copy still on a card reads "discarded" and never re-imports (deleting a trip
  names what goes from where, and asks you to type its name when the cloud holds
  the only copy, as with an archived trip). **Pull** others'
  footage down from the cloud into a trip; a per-clip provenance badge plus the trip
  card show whose is whose. Every relocation keeps files, ledger, marks, cut clips,
  and cloud in step, and never claims a cloud safety it can't prove (an offline move
  drops the destination to "sharing unknown"). **Move all to…** (merge) carries
  only clips that are on this computer, so it refuses while a trip has clips of
  yours only in the cloud, as after an archive: bring them back first (Sync →
  Freed here, still in the cloud). Engine in `organize.rs` / `remove.rs` /
  `pull.rs`, headlessly tested.
- [x] **7 — Sync**: replace the one-shot `share=shared` flag with a live, computed
  sync status per trip. A persisted **baseline of *intended* cloud contents** is
  diffed against local files and the live cloud listing to surface exactly what's
  owed — **to share**, **to pull** (footage others added), **remove from cloud**
  (an offline delete no longer forgets its cleanup — the leftover reads as a
  zombie to clear), **removed-upstream** orphans, and **conflicts** — in a **Sync
  panel**, with owed moves/renames/purges **queued and replayed** when the remote
  returns. Deriving deletion from *intent* (not local absence) means **archive**
  reads as in-sync rather than a phantom delete; "safe to clear" now comes from the
  baseline, so a post-share import stops falsely reading as safe. **Rename** moves
  the trip's whole cloud folder in one server-side move, so the people it's shared
  with keep it, friends' footage included: Nextcloud keys a share to the folder's
  file id, which the move keeps (checked on the author's server); a trip of
  friends' footage alone takes its folder along too. When the new name is
  already in the cloud only your own subfolder moves, since a move into an
  existing folder merges file by file and the shares stay on the old one. Share,
  Cut and Sync run in the
  background, so an op that moves or removes a trip's files (Rename, Move all,
  Move, Delete, Archive, Copy again, removing a duplicate) refuses while another op
  is working on that trip and says which; try again once it finishes. A quick
  cloud call (a move, a delete, a listing) gives up within about a minute when the
  server stops answering (15 s to connect, 30 s without data, two tries; rclone's
  own defaults allow about 50 minutes), and the Sync dialog's **Stop** ends one
  at once. Stop ends only the Sync sweep or plan running when it is pressed: a
  Share, Cut, Archive or card reclaim running beside it, or begun later, runs
  to its end. A queued op whose change is already in the cloud, as when a
  call was cut off after the server acted, leaves the queue on the next Sync, and
  a replay that gets no answer leaves the rest of the queue for the next one.
  **A trip's cloud folder holding none of your footage though this computer last
  saw some there** (in its baseline, or by its share flag for a trip shared before
  baselines were kept) stops Sync and Share for that trip rather than reading as
  a cloud emptied on purpose, which would forget every freed clip's cloud copy and
  re-upload the rest; most often `REEL_REMOTE` names the wrong folder. A friend
  taking all of their footage away from a trip that holds none of yours is
  theirs to do, and reads as removed upstream. If you emptied the
  trip's cloud folder on purpose, empty its baseline
  (`: > ~/.local/state/reel/synced/<trip>.tsv`) and Sync or Share again; the
  same goes for every trip you emptied when the check of the whole cloud
  folder refuses. Engine in
  `sync.rs` / `store.rs` / `busy.rs`, headlessly tested.
- [x] **8 — Per-trip sharing**: share one trip's cloud folder with specific people
  instead of exposing the whole cloud. A per-trip **Sharing panel** (⋯ → Sharing…)
  lists who a trip is shared with and adds/revokes friends, driving the **OCS Share
  API** from `share.rs`. The add box is a combobox: a **dropdown of people you
  already share with** (unioned network-free from the local share caches) plus live
  Nextcloud search as you type, so you rarely have to type a full username. Each pushed
  trip's card carries a one-click sharing chip that opens the panel — a quiet
  **🔗 Share…** when it's shared with nobody yet, brightening to **🔗 Shared · N**
  once you add people (so sharing a trip never means digging through the ⋯ menu).
  The state comes from a network-free per-trip cache every share op maintains, so
  the dashboard stays fast (a background sweep warms the chips on launch). No second
  login: the Nextcloud base URL, user, and password are reused from the rclone
  webdav remote (`rclone config dump` + `rclone reveal`), and requests go out
  through curl with the credentials fed on stdin (never argv). A non-Nextcloud cloud
  disables the panel with a reason; the parsing/URL logic is unit-tested.
  **Friend side:** set each collaborator's Nextcloud *Default share folder* to
  `Reels`, so a shared trip lands at `Reels/<trip>` where their
  `REEL_REMOTE=nextcloud:Reels` already looks — no per-trip reconfiguration.
- [x] **9 — Deduplicate**: a whole-library **duplicate finder** — the same clip in
  more than one trip, or a cloud folder orphaned by a reorg. Scans local footage
  (free) plus one recursive cloud listing, groups clips by content identity
  (`basename` + size), and prunes the extras down to one canonical copy — local
  *and* cloud — at your pick (a fully-synced copy in a named trip beats a cloud-only
  orphan). Unlike a permanent delete it **never tombstones** — the content lives on
  in the kept copy, so it stays importable — and never removes a copy it can't prove
  has a survivor (a local↔local prune re-checks the content id first). Engine in
  `dedup.rs`, headlessly tested; a topbar **Duplicates** panel drives it.

Poster-frame **thumbnails** (ffmpeg, cached by content id) and a **black-and-
white, per-trip-colour redesign** (see `PRODUCT.md`) landed ahead of Phase 5:
each trip gets its own colour, trip cards and card sessions lead with the
footage. Each trip also shows **what's yours vs. pulled from others** (by
`<trip>/<person>/` folder) and your **share status** — the latter from `.reel`'s
`share=` line, shown as "unknown" until a verified push records it.

The inserted card can be **previewed** before importing (click a session's contact
strip to skim it full-screen, read-only; a click on one of its frames starts at that
capture). **Photos are first-class captures**
alongside video — pictures and DJI **panoramas** import, cluster into sessions,
push, and clear exactly like clips (a panorama is imported as the drone's single
finished, stitched image, not its raw source frames; those frames are swept off the
card with it once it's safely inCloud). So a friend's mixed photo+video contribution
just works. The card can also be **cleared offline** (a subdued escape hatch) when
there's no internet to verify the cloud first — the footage then rests on its single
local copy, with a warning.

Import, Review, Cut, Edit, Share, card reclaim, and archive match the `reel`
script; reorganize (move/rename/merge), permanent delete, pull-from-cloud,
card preview, and mixed photo/video import go beyond it. Packaged on the AUR as
`reel-git`.
