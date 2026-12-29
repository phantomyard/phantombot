#!/bin/sh
# The `phantombot` command, beside the app's own. Any phantombot already there
# belongs to something else and stays, even a link that looks like this one:
# the marker tells prerm.sh that this package made it.
set -e
link=/usr/bin/phantombot
made=/var/lib/phantomyard-ai/made-phantombot-link
if [ "$1" = configure ] && [ ! -e "$link" ] && [ ! -L "$link" ]; then
  ln -s phantomyard-ai "$link"
  mkdir -p "${made%/*}"
  : >"$made"
fi
