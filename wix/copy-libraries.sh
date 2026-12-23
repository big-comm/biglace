#!/usr/bin/env bash
# Copies what biglace.exe loads at run time, from an MSYS2 UCRT64 prefix, into
# the folder the installer packs. Every DLL sits beside the executable: GLib,
# GTK and GStreamer then look for lib/ and share/ in that folder.
#
# Usage: wix/copy-libraries.sh BIGLACE_EXE PREFIX STAGE_DIR
set -euo pipefail

exe=${1:?biglace.exe}
prefix=${2:?UCRT64 prefix}
stage=${3:?folder to create}
objdump=${OBJDUMP:-objdump}

if [[ -e $stage ]]; then
  printf '%s already exists\n' "$stage" >&2
  exit 1
fi

# The elements the rooms, the calls, the remote screen and the voice messages
# name, plus the demuxers and decoders playbin picks for a received file.
plugins=(
  app audioconvert audiomixer audioparsers audioresample audiotestsrc autodetect
  compositor coreelements flac id3demux isomp4 jpeg level libav matroska
  mediafoundation mpg123 nvcodec ogg openh264 opus opusparse playback rtp
  rtpmanager typefindfunctions videoconvertscale videofilter videoparsersbad
  videorate videotestsrc volume vorbis vpx wasapi2 wavparse x264
)

mkdir -p "$stage"/lib/gstreamer-1.0 "$stage"/lib/gio/modules \
  "$stage"/share/{glib-2.0/schemas,icons,locale}
for plugin in "${plugins[@]}"; do
  cp "$prefix/lib/gstreamer-1.0/libgst$plugin.dll" "$stage/lib/gstreamer-1.0/"
done
cp "$prefix"/lib/gio/modules/*.dll "$stage/lib/gio/modules/"
cp -R "$prefix/lib/gdk-pixbuf-2.0" "$stage/lib/"
find "$stage/lib/gdk-pixbuf-2.0" -name '*.a' -delete
# GLib starts gdbus.exe as the session bus a second BigLace finds the first on.
cp "$prefix"/bin/{gdbus,gspawn-win64-helper,gspawn-win64-helper-console}.exe "$stage/"
cp "$prefix/share/glib-2.0/schemas/gschemas.compiled" "$stage/share/glib-2.0/schemas/"
cp -R "$prefix"/share/icons/{Adwaita,hicolor} usr/share/icons/hicolor "$stage/share/icons/"
# Written by a package hook, without BigLace's own icons.
rm -f "$stage/share/icons/hicolor/icon-theme.cache"
cp -R usr/share/locale/. "$stage/share/locale/"

# A DLL that the prefix does not have belongs to Windows.
mapfile -t pending < <(find "$stage" -name '*.dll' -o -name '*.exe')
pending+=("$exe")
while ((${#pending[@]})); do
  imports=$(LC_ALL=C "$objdump" -p "${pending[@]}" | awk '/DLL Name:/ {sub(/\r$/, "", $3); print $3}' | sort -u)
  pending=()
  for dll in $imports; do
    if [[ -e $prefix/bin/$dll && ! -e $stage/$dll ]]; then
      cp "$prefix/bin/$dll" "$stage/"
      pending+=("$stage/$dll")
    fi
  done
done

# Both missing means the imports were not read, not that Windows has them.
for dll in libgtk-4-1.dll libgstreamer-1.0-0.dll; do
  if [[ ! -e $stage/$dll ]]; then
    printf '%s was not copied\n' "$dll" >&2
    exit 1
  fi
done

du -sh "$stage"
