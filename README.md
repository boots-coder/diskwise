# diskwise

**See what fills your Mac's disk, what deleting it would *really* free, and put it back if you were wrong.**

[中文说明](README.zh-CN.md) · [![CI](https://github.com/boots-coder/diskwise/actions/workflows/ci.yml/badge.svg)](https://github.com/boots-coder/diskwise/actions/workflows/ci.yml)

![Tick the safe items, move them to the Trash, delete for good, and compare predicted with measured](docs/demo/clean-en.gif)

Most disk cleaners show a folder's size and call it the space you will get back. On APFS that is often wrong: cloned files and hard links share disk blocks, so a 12.6 GB cache can free only 2.7 GB. Many of them also erase files on the spot.

diskwise does two things differently:

- **Honest numbers.** Every item has two sizes: what it appears to take, and what deleting it actually frees. Tick several items and you get the figure for deleting them *together*. After a real deletion it measures the free space and shows predicted next to measured.
- **Hard to break.** Nothing is erased when you clean. Items go to the Trash, every move is written to an undo journal first, and one click puts everything back where it was.

All images on this page were recorded in `diskwise demo`, a made-up disk that ships with the tool.

## Install

Requires macOS on APFS, Apple silicon or Intel.

With Homebrew:

```sh
brew tap boots-coder/diskwise https://github.com/boots-coder/diskwise
brew install boots-coder/diskwise/diskwise
```

The full name in the second line matters: recent Homebrew versions only load a formula from a third-party tap when you name it in full (or run `brew trust` first).

Or build from source with a Rust toolchain:

```sh
git clone https://github.com/boots-coder/diskwise.git && cd diskwise
cargo build --release    # the binary is target/release/diskwise
```

Then:

```sh
diskwise demo    # a made-up disk: nothing on yours is read or touched
diskwise         # scan your disk and open the local page
```

The page is served on `127.0.0.1` only. For a complete scan, give your terminal Full Disk Access (System Settings → Privacy & Security); without it macOS hides some folders and diskwise tells you how many it could not read.

## Listed size is not what you get back

![A uv cache that takes 12.6 GB frees only 2.7 GB on its own, because it shares blocks with two virtual environments](docs/demo/honest-numbers-en.gif)

`uv`, `pnpm`, `cp -c` and the Finder's Duplicate command all create APFS clones or hard links: several files, one set of disk blocks. Delete one of them and the blocks stay in use by the others.

diskwise reads each file's clone and link information during the scan and works out, for every item:

- **Frees**: what you get back by deleting just this item.
- **Size**: what it appears to take, shared blocks included.
- **Who it shares with**: which other items must go too before the shared part is freed.

The selection bar always shows the figure for the items you ticked, taken together.

## Nothing is lost by accident

![Two items are moved to the Trash and then put back](docs/demo/undo-en.gif)

- **Trash only.** Cleaning moves items to the Trash with an atomic rename. It never overwrites anything already there.
- **Undo journal.** Each move is written to a journal before it happens. Undo a whole batch or a single item, from the page or with `diskwise undo last`.
- **A second look before moving.** Right before the move, each item is checked again: still there, same kind of thing, not changed since the scan, no program running from inside it, and its owning app not running. Anything that fails is skipped with the reason shown.
- **Deleting for good is a separate step.** Items in the Trash still take space. When you are sure, "Delete for good" takes two clicks, removes only what diskwise itself moved, and then measures how much space really came back.

![Protected folders, the Photos library and iCloud Drive cannot be ticked](docs/demo/guardrails-en.gif)

Some things cannot be cleaned from diskwise at all:

- folders on your protect list (`protect.txt`);
- keys and credentials: `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, `~/.config`, Keychains;
- cloud-synced folders (iCloud Drive, `~/Library/CloudStorage`), where a local delete also deletes the cloud copy;
- libraries that only their own app should edit: Photos, Mail, Messages, Calendars, Contacts;
- AI coding tools' history: `~/.claude`, `~/.codex`;
- system areas, other users' files, and whole top-level folders such as `~/Documents`.

## Where the space is

![Hover and click through the treemap](docs/demo/treemap-en.gif)

Bigger boxes take more space; the darker the violet, the more confident diskwise is that the item can go, and gray is not a candidate. Click a folder name to zoom in, click a box to jump to its row.

Every row says what the item is, how to remove it properly (for example `ollama rm`, or "delete from inside Photos"), and why it got its verdict: which rule matched, when it was last used, whether the git repository around it has been pushed.

## In the terminal

![diskwise report in a terminal, then the same data as JSON](docs/demo/terminal-en.gif)

| Command | What it does |
| --- | --- |
| `diskwise` | Open the local page; scans first if there is no result yet |
| `diskwise scan` | Rescan and print a summary |
| `diskwise report [--top N] [--by-size] [--json]` | Print a summary of the last scan |
| `diskwise history` | Show the cleanup history (the undo journal) |
| `diskwise undo <id\|last>` | Put a batch that is still in the Trash back |
| `diskwise demo [--report]` | Try everything on a made-up disk |

Common options: `--root PATH`, `--port N`, `--no-open`, `--lang en|zh`.

## Guessing what unknown files are (optional, experimental)

Rules recognise caches, build output, dependencies, model downloads, installers and so on. For big items the rules cannot identify, diskwise can describe them to a language model by their metadata (path, name, size, dates, file type) and ask what they probably are.

- You get a quote for the exact number of items first. Nothing is sent until you click.
- Any OpenAI-compatible endpoint works, including a local one, in which case nothing leaves your Mac.
- Folders listed in `local-only.txt`, and chat, mail, photo and browser data, are never sent.

This part has not been run against a live endpoint yet; treat it as experimental.

## Where things are kept

Scan results, the undo journal and settings live in `~/.diskwise/` (or in `data/` and `config/` next to the source when you run from a checkout). diskwise never cleans its own folder.

## Development

```sh
cargo test
```

The end-to-end tests build a made-up home folder in a temp directory and run the real binary against it: scan, clean, undo, delete for good. They never read or touch your own files or your Trash. CI runs them on every push.

Pushing a tag like `v0.1.0` builds a universal binary, publishes it as a release and points the Homebrew formula at it.

## Status

Early, and built for one Mac first. On the list: a shareable summary image, and turning identical files into APFS clones instead of deleting them.

## License

[MIT](LICENSE)
