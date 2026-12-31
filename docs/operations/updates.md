# Update Phantombot

```bash
phantombot update --check
phantombot update
phantombot update --force --restart
```

Updates download to a temporary file, verify the published SHA-256 checksum,
and atomically replace the live binary. The platform service is restarted only
when requested or when the calling surface explicitly performs that action.

## Stable and preview rings

A maintainer publishes a Preview of what is on `main`, as a GitHub prerelease;
merging on its own publishes nothing. Preview hosts can install it immediately. Stable hosts use GitHub's latest stable release and
see a build only after a human promotes the already-published prerelease.

```toml
update_channel = "preview" # default is "stable"
```

`PHANTOMBOT_UPDATE_CHANNEL` overrides the file setting. Invalid values fall
back to stable. `phantombot doctor` reports the active ring and version.

Promotion does not rebuild: it flips the prerelease flag on the exact artifacts
that soaked on preview. To roll a preview host back, switch it to stable and run
`phantombot update`; version comparison is based on equality, so installing a
lower stable version is supported.

The desktop app has its own switch in Settings > Updates. Changing it from
Preview to Stable offers the current stable version, also when its number is
lower. That holds only for the version that was running at the switch, and it is
used up when the app starts installing another version. An install that fails
gives it back, so it can be tried again. If the app cannot save that it is used
up, or cannot read back whether it is, it installs nothing and says so. On Windows the app closes once the
installer has started, so it cannot see a failure after that: choose Preview and
then Stable again to retry. An app that was never switched back is only ever
offered a newer version, so a Preview build installed by hand stays. As with any
update, nothing is installed before you press the button.

Installing an older version by hand, outside the app, does not use up the way
back if that version is too old to know it. Putting the same Preview back can
then offer Stable once more. The same goes for `/update` in the terminal if the
app cannot save its settings at that moment: the other version is already there.

Documentation-only merges do not build binaries or create releases. See the
workflow comments for the conservative path classification.
