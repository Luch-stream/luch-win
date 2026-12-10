#!/bin/sh
# Builds the part of FFmpeg luch-win links in statically for its receiver (src/win/ffdec.c, src/win/decode.rs):
# libavcodec and libavutil with only the H.264, HEVC and AV1 decoders and their D3D11VA hardware paths, and dav1d for
# AV1 on the processor. LGPL: no --enable-gpl, no --enable-nonfree. And the converter's (src/win/conv.c, luchd's
# conv.c: a file the TV cannot play as it is, PROTOCOL.md 4b): libavformat, libswscale and libswresample, the
# demuxers and decoders of what people play and of the picture subtitles it burns in, Media Foundation's hardware
# encoders for the picture and OpenH264 (BSD-2) for H.264 on the processor where the PC has none of them, FFmpeg's own
# AAC and AC-3 for the sound, zlib for Matroska's compressed tracks, the MP4 muxer of the HLS pieces and the Matroska
# one of the picture subtitles sent beside; the same set as luch-linux's CI builds for luchd.
#
#   ffmpeg/build.sh [TARGET]        TARGET: x86_64-pc-windows-gnu (the default)
#
# The result is ffmpeg/out/TARGET/{include,lib}, which build.rs finds by itself (or LUCH_FFMPEG_DIR=...). It needs a
# mingw-w64 cross compiler (x86_64-w64-mingw32-gcc), make, nasm, meson, ninja, pkg-config, curl, xz and bzip2; a run
# takes about a minute and is done once: build.rs only links what is there.
set -eu

TARGET=${1:-x86_64-pc-windows-gnu}
case "$TARGET" in
x86_64-pc-windows-gnu) CROSS=x86_64-w64-mingw32 ARCH=x86_64 ;;
*) echo "unsupported target $TARGET" >&2; exit 1 ;;
esac

FFMPEG=8.1.3
FFMPEG_SHA256=7138d28c96d9d3e3af4ee3d8cad72741f8ffb40da90c1112235dea3ecd3178a3
DAV1D=1.5.3
DAV1D_SHA256=e099f53253f6c247580c554d53a13f1040638f2066edc3c740e4c2f15174ce22
OPENH264=2.6.0
OPENH264_SHA256=558544ad358283a7ab2930d69a9ceddf913f4a51ee9bf1bfb9e377322af81a69
ZLIB=1.3.1
ZLIB_SHA256=9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23

HERE=$(cd "$(dirname "$0")" && pwd)
SRC="$HERE/src"
OUT="$HERE/out/$TARGET"
WORK="$HERE/src/build-$TARGET"
JOBS=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)
mkdir -p "$SRC" "$WORK"
rm -rf "$OUT"
mkdir -p "$OUT"

fetch() { # url file sha256
    if [ ! -f "$SRC/$2" ]; then
        curl -fsSL -o "$SRC/$2.part" "$1"
        mv "$SRC/$2.part" "$SRC/$2"
    fi
    echo "$3  $SRC/$2" | sha256sum -c - >/dev/null || { echo "$2: checksum mismatch" >&2; exit 1; }
}

fetch "https://ffmpeg.org/releases/ffmpeg-$FFMPEG.tar.xz" "ffmpeg-$FFMPEG.tar.xz" $FFMPEG_SHA256
fetch "https://code.videolan.org/videolan/dav1d/-/archive/$DAV1D/dav1d-$DAV1D.tar.bz2" "dav1d-$DAV1D.tar.bz2" $DAV1D_SHA256
fetch "https://github.com/cisco/openh264/archive/refs/tags/v$OPENH264.tar.gz" "openh264-$OPENH264.tar.gz" $OPENH264_SHA256
fetch "https://zlib.net/fossils/zlib-$ZLIB.tar.gz" "zlib-$ZLIB.tar.gz" $ZLIB_SHA256

cd "$WORK"
rm -rf ffmpeg-* dav1d-* openh264-* zlib-*
tar -xJf "$SRC/ffmpeg-$FFMPEG.tar.xz"
tar -xjf "$SRC/dav1d-$DAV1D.tar.bz2"
tar -xzf "$SRC/openh264-$OPENH264.tar.gz"
tar -xzf "$SRC/zlib-$ZLIB.tar.gz"

# zlib (zlib licence), static: Matroska's compressed tracks (mkvmerge compresses subtitle tracks with it).
make -C "zlib-$ZLIB" -f win32/Makefile.gcc PREFIX=$CROSS- BINARY_PATH="$OUT/bin" INCLUDE_PATH="$OUT/include" \
    LIBRARY_PATH="$OUT/lib" install >/dev/null

# dav1d (BSD-2), static, with its assembly; AV1 on the processor when the GPU has no AV1 decoder. 8-bit only, as
# Luch streams are (half the size of the library).
cat >cross.txt <<EOF
[binaries]
c = '$CROSS-gcc'
cpp = '$CROSS-g++'
ar = '$CROSS-ar'
strip = '$CROSS-strip'
windres = '$CROSS-windres'
nasm = 'nasm'
[host_machine]
system = 'windows'
cpu_family = '$ARCH'
cpu = '$ARCH'
endian = 'little'
EOF
meson setup "dav1d-$DAV1D/build" "dav1d-$DAV1D" --cross-file cross.txt --prefix="$OUT" --libdir=lib \
    --buildtype=release --default-library=static -Dbitdepths=8 -Denable_tools=false -Denable_tests=false \
    -Denable_examples=false >/dev/null
ninja -C "dav1d-$DAV1D/build" install >/dev/null

# OpenH264 (BSD-2), static, with its assembly: H.264 on the processor for the converter where Media Foundation has no
# H.264 encoder (no GPU behind it, a Windows Server without its media features). Its C++ runtime is linked in
# statically too (build.rs).
meson setup "openh264-$OPENH264/build" "openh264-$OPENH264" --cross-file cross.txt --prefix="$OUT" --libdir=lib \
    --buildtype=release --default-library=static -Dtests=disabled >/dev/null
ninja -C "openh264-$OPENH264/build" install >/dev/null
# Its pkg-config says nothing of the C++ runtime a static link needs (FFmpeg's configure links a test with it).
sed -i 's/^Libs: \(.*\)$/Libs: \1 -lstdc++/' "$OUT/lib/pkgconfig/openh264.pc"

cd "ffmpeg-$FFMPEG"
PKG_CONFIG_PATH="$OUT/lib/pkgconfig" PKG_CONFIG_LIBDIR="$OUT/lib/pkgconfig" ./configure \
    --prefix="$OUT" --target-os=mingw32 --arch=$ARCH --cross-prefix=$CROSS- --enable-cross-compile \
    --pkg-config=pkg-config --pkg-config-flags=--static \
    --extra-cflags="-I$OUT/include" --extra-ldflags="-L$OUT/lib" --enable-zlib \
    --enable-static --disable-shared --disable-programs --disable-doc --disable-debug \
    --disable-autodetect --disable-everything --disable-network \
    --disable-avdevice --disable-avfilter --enable-swscale --enable-swresample \
    --enable-w32threads --enable-d3d11va --enable-libdav1d --enable-libopenh264 --enable-mediafoundation \
    --enable-decoder=h264,hevc,av1,libdav1d \
    --enable-decoder=vp8,vp9,mpeg1video,mpeg2video,mpeg4,msmpeg4v3,vc1,wmv3,theora,mjpeg,aac,aac_latm,ac3,eac3,dca \
    --enable-decoder=truehd,mlp,mp3,mp2,opus,vorbis,flac,alac,wmav2,wmapro,pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le \
    --enable-decoder=pcm_s16be,pcm_bluray,pcm_dvd,pgssub,dvdsub,dvbsub \
    --enable-encoder=h264_mf,hevc_mf,av1_mf,libopenh264,aac,ac3 \
    --enable-protocol=file --enable-demuxer=matroska,mov,mpegts,avi,flv,mpegps,asf,ogg,mp3,flac,wav,aac \
    --enable-muxer=mp4,matroska \
    --enable-parser=h264,hevc,vp8,vp9,av1,mpegvideo,mpeg4video,vc1,aac,ac3,dca,mlp,mpegaudio,opus,vorbis,flac,dvdsub,dvbsub \
    --enable-hwaccel=h264_d3d11va,h264_d3d11va2,hevc_d3d11va,hevc_d3d11va2,av1_d3d11va,av1_d3d11va2 \
    >"$WORK/configure.log" || { tail -30 "$WORK/configure.log" "ffbuild/config.log" >&2; exit 1; }
# Whole words: what the converter (src/win/conv.c) needs is there.
for want in h264_d3d11va2 hevc_d3d11va2 av1_d3d11va2 libdav1d libopenh264 h264_mf hevc_mf av1_mf matroska mpegts mp4 swscale pgssub \
    swresample zlib; do
    grep -qw "$want" "$WORK/configure.log" || { echo "configure left out $want" >&2; exit 1; }
done
make -j"$JOBS" >"$WORK/make.log" 2>&1 || { tail -30 "$WORK/make.log" >&2; exit 1; }
make install >/dev/null
echo "FFmpeg $FFMPEG, dav1d $DAV1D, OpenH264 $OPENH264, zlib $ZLIB in $OUT"
