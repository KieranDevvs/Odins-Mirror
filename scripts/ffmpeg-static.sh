#!/bin/sh
# Configure and build a trimmed, static FFmpeg with MSVC (run by
# build-ffmpeg-static.ps1 inside MSYS2 with the Visual Studio environment).
#
# Only what Odin's Mirror uses: the hardware encoders (NVENC, AMF, Quick Sync)
# for H.264/HEVC/AV1, the H.264/HEVC/AV1 decoders with D3D11VA/DXVA2
# acceleration, and swscale. LGPL only (no --enable-gpl / nonfree).
set -eu
SRC="$1"      # FFmpeg source dir
DEPS="$2"     # prefix with nv-codec-headers, AMF headers, oneVPL
PREFIX="$3"   # install prefix
BUILD="$4"    # out-of-tree build dir

mkdir -p "$BUILD"
cd "$BUILD"
export PKG_CONFIG_PATH="$DEPS/lib/pkgconfig"

"$SRC/configure" \
  --toolchain=msvc --arch=x86_64 --target-os=win64 \
  --prefix="$PREFIX" \
  --enable-static --disable-shared \
  --disable-programs --disable-doc --disable-debug \
  --disable-autodetect --disable-everything --disable-network \
  --disable-avdevice --disable-avfilter \
  --enable-avcodec --enable-avformat --enable-avutil --enable-swscale --enable-swresample \
  --enable-ffnvcodec --enable-nvenc --enable-amf --enable-libvpl \
  --enable-d3d11va --enable-dxva2 \
  --enable-encoder=h264_nvenc,hevc_nvenc,av1_nvenc,h264_amf,hevc_amf,av1_amf,h264_qsv,hevc_qsv,av1_qsv \
  --enable-decoder=h264,hevc,av1 \
  --enable-hwaccel=h264_d3d11va,hevc_d3d11va,av1_d3d11va,h264_d3d11va2,hevc_d3d11va2,av1_d3d11va2,h264_dxva2,hevc_dxva2,av1_dxva2 \
  --enable-parser=h264,hevc,av1 \
  --pkg-config-flags=--static \
  --extra-cflags="-MT -I$DEPS/include" \
  --extra-ldflags="-LIBPATH:$DEPS/lib" \
  --extra-libs="advapi32.lib ole32.lib"

make -j"$(nproc)"
make install
