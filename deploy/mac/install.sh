#!/bin/bash
# The release includes this script with its exact version and checksum filled in.
install_gratefulagents() {
  set -euo pipefail
  export PATH=/usr/bin:/bin:/usr/sbin:/sbin
  if [[ $(uname -s) != Darwin ]] || (( $(sw_vers -productVersion | cut -d. -f1) < 12 )); then
    echo 'gratefulagents needs macOS 12 or later.' >&2
    exit 1
  fi
  name=gratefulagents.app
  apps=$HOME/Applications
  for app in "$apps/$name" "/Applications/$name"; do
    if [[ -e $app || -L $app ]]; then
      echo 'Already installed. Choose gratefulagents → Check for Updates… in the app.'
      return
    fi
  done

  mkdir -p "$apps"
  work=$(mktemp -d "$apps/.gratefulagents.XXXXXXXX")
  trap 'rm -rf "$work"' EXIT
  echo 'Downloading gratefulagents @VERSION@…'
  curl -q -fsSL --proto '=https' --retry 3 -o "$work/app.zip" \
    'https://github.com/gratefulagents/gratefulagents/releases/download/v@VERSION@/gratefulagents.zip'
  (cd "$work" && echo '@SHA256@  app.zip' | shasum -a 256 -c -)
  ditto -x -k "$work/app.zip" "$work"
  app=$work/$name
  codesign --verify --deep --strict "$app"
  [[ $(plutil -extract CFBundleIdentifier raw "$app/Contents/Info.plist") == com.gratefulagents.gratefulagents ]]
  # A release from deploy/release has nothing for Intel Macs.
  if [[ $(sysctl -n hw.optional.arm64 2>/dev/null) != 1 && $(file -b "$app/Contents/MacOS/gratefulagents") != *x86_64* ]]; then
    echo 'This release needs a Mac with Apple silicon.' >&2
    exit 1
  fi
  xattr -dr com.apple.quarantine "$app"
  mv -n "$app" "$apps/"
  open "$apps/$name"
}

install_gratefulagents
