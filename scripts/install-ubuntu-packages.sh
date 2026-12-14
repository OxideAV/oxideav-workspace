#!/usr/bin/env bash
# Both media jobs use only Ubuntu packages. An unavailable third-party feed
# on a hosted runner must not block updates from the Ubuntu archive.
set -euo pipefail

sources=/etc/apt/sources.list.d/ubuntu.sources
if [[ ! -s "$sources" ]]; then
    sources=/etc/apt/sources.list
fi
if [[ ! -s "$sources" ]]; then
    echo "No Ubuntu package sources found on the runner" >&2
    exit 1
fi

options=(-o "Dir::Etc::sourcelist=$sources" -o Dir::Etc::sourceparts=-)
sudo apt-get "${options[@]}" update
sudo apt-get "${options[@]}" install -y "$@"
