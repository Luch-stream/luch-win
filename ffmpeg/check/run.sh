#!/bin/sh
# ffdec.c's processor path without a device (the pictures kept in memory) on this machine's own FFmpeg, no Windows
# needed: a 10 s 1080p60 H.264 clip decoded with each picture held until the next is out, as the presenter holds it.
# Fails when a held picture is written over or shares its memory with the next; prints the time luch_dec_receive
# takes per picture (the NV12 copy). Needs ffmpeg (with libx264), pkg-config and FFmpeg's headers and libraries.
#
#   ffmpeg/check/run.sh
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
ffmpeg -loglevel error -y -f lavfi -i testsrc2=size=1920x1080:rate=60 -t 10 -c:v libx264 -preset veryfast -bf 0 \
    -g 120 -pix_fmt yuv420p -f h264 "$WORK/clip.h264"
# d3d11.h here: the few names ffdec.c and hwcontext_d3d11va.h use, for the path that needs no device.
cc -O2 -w -I "$HERE" $(pkg-config --cflags libavcodec libavutil) "$HERE/memory.c" \
    $(pkg-config --libs libavcodec libavutil) -o "$WORK/memory"
"$WORK/memory" "$WORK/clip.h264"
