#!/bin/sh
# Takes back what postinst.sh made, and nothing else.
set -e
link=/usr/bin/phantombot
if [ "$1" = remove ] && [ "$(readlink "$link" || true)" = phantomyard-ai ]; then
  rm -f "$link"
fi
