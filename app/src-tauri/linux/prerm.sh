#!/bin/sh
# Takes back what postinst.sh made, and nothing else.
set -e
link=/usr/bin/phantombot
made=/var/lib/phantomyard-ai/made-phantombot-link
if [ "$1" = remove ] && [ -e "$made" ]; then
  if [ "$(readlink "$link" || true)" = phantomyard-ai ]; then
    rm -f "$link"
  fi
  rm -f "$made"
  rmdir "${made%/*}" 2>/dev/null || true
fi
