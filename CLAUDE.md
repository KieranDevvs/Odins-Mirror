# Working on Odin's Mirror

## Every new feature: README and screenshots

A feature isn't done until the docs show it. In the same commit as the feature:

- **README.md**: add it to the section that covers it (or a new one, plus the Contents list), the Highlights if
  it's notable, the Settings row of the tab table if it adds a setting, and the Status paragraph.
- **docs/screenshots/**: retake every screenshot whose screen the feature changes, and add one if it adds a
  screen or a notable setting (and reference it in the README's Screenshots table).

How to take them (never show the real desktop, wallpaper or real names and addresses):

- Run a test copy with its own settings: `ODINS_MIRROR_CONFIG_DIR=<scratch folder>`,
  `ODINS_MIRROR_AUTOMATION=1`, and `COMPUTERNAME=GAMING-PC` for the host name.
- Keep out of the user's way: `ODINS_MIRROR_TEST_OFFSCREEN=1` keeps the copy's windows off the desktop, and turn off or
  mute the test host's audio unless the test needs it (viewers would echo what the PC is playing).
- Drive it and capture with `scripts\ui.ps1` (`click`, `scroll`, `screenshot --in main <file>`). That captures
  only the window, even when it's behind others (not while minimised).
- Crop to the content as the existing screenshots are, and keep fake data consistent with them (Living room PC,
  Office laptop, Media server, 192.168.1.x addresses).

## Releases

`scripts\release.ps1` refuses to release when code changed since the last release tag but README.md didn't, or
when UI code changed but docs/screenshots didn't. Update them first; `-SkipDocsCheck` is only for releases
that change nothing anyone can see (say so in the notes).

Commit each feature separately before releasing. The **Check** workflow builds and tests the app on Linux and
macOS for every push: code for those systems can't be built on the Windows machine releases come from, so push
it (a branch is fine) and make sure Check passes before it goes in a release.
