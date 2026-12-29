#!/bin/sh
# The `phantombot` command, beside the app's own. Any phantombot already there
# belongs to something else and stays.
set -e
link=/usr/bin/phantombot
if [ "$1" = configure ] && [ ! -e "$link" ] && [ ! -L "$link" ]; then
  ln -s phantomyard-ai "$link"
fi
