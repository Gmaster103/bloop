# Development environment

Facts recorded by the Task 1 environment check. Re-run `cargo test -p bloop-core` after any
toolchain or FFmpeg change; `ffmpeg_has_required_encoders` in `crates/bloop-core/src/lib.rs`
fails loudly if the encoders disappear.

## Toolchain

```
cargo 1.100.0 (3acc79c0c 2026-11-05)
rustc 1.100.0 (0ef1bc386 2026-11-09)
rustfmt 1.11.0-stable
clippy 0.1.100
```

Channel is stable, pinned by `rust-toolchain.toml` with the `rustfmt` and `clippy` components.

## FFmpeg

`FFMPEG_DIR` must point at the directory holding `include/` and `lib/`:

```
D:\dev\_tools\ffmpeg-n8.1-shared\ffmpeg-n8.1-latest-win64-gpl-shared-8.1
```

`ffmpeg -version`, first line:

```
ffmpeg version n8.1.3-36-ge22a4510c9-20261118 Copyright (c) 2000-2026 the FFmpeg developers
```

Configuration line (note `--enable-gpl --enable-version3 --enable-shared`, libplacebo present,
and no `avfilter`/`avdevice` omissions):

```
configuration: --prefix=/ffbuild/prefix --pkg-config-flags=--static --pkg-config=pkg-config --cross-prefix=x86_64-w64-mingw32- --arch=x86_64 --target-os=mingw32 --enable-gpl --enable-version3 --disable-debug --enable-shared --disable-static --disable-w32threads --enable-pthreads --enable-iconv --enable-zlib --enable-libxml2 --enable-libvmaf --disable-libxcb --disable-xlib --enable-fontconfig --enable-libharfbuzz --enable-libfreetype --enable-libfribidi --enable-lcms2 --enable-vulkan --enable-libshaderc --enable-libdav1d --enable-libvorbis --enable-librav1e --enable-librsvg --disable-libpulse --enable-gmp --enable-lzma --enable-liblcevc-dec --enable-opencl --enable-amf --enable-libaom --enable-avisynth --enable-chromaprint --enable-libdavs2 --enable-libdvdread --enable-libdvdnav --disable-libfdk-aac --enable-ffnvcodec --enable-cuda-llvm --enable-frei0r --enable-libgme --enable-libkvazaar --enable-libaribb24 --enable-libaribcaption --enable-libass --enable-libbluray --enable-libjxl --enable-libmp3lame --enable-libopus --enable-libplacebo --enable-librist --enable-libssh --enable-libtheora --enable-libvpx --enable-libwebp --enable-libzmq --enable-lv2 --enable-libvpl --enable-openal --enable-liboapv --enable-libopencore-amrnb --enable-libopencore-amrwb --enable-libopenh264 --enable-libopenjpeg --enable-libopenmpt --enable-librubberband --enable-schannel --enable-sdl2 --enable-libsnappy --enable-libsoxr --enable-libsrt --enable-libsvtav1 --enable-libtwolame --enable-libuavs3d --disable-libdrm --enable-vaapi --enable-vapoursynth --enable-libvidstab --enable-libvvenc --disable-whisper --enable-libx264 --enable-libx265 --enable-libxavs2 --enable-libxvid --enable-libzimg --disable-libzvbi --extra-cflags=-DLIBTWOLAME_STATIC --extra-cxxflags= --extra-libs=-lgomp --extra-ldflags=-pthread --extra-ldexeflags= --cc=x86_64-w64-mingw32-gcc --cxx=x86_64-w64-mingw32-g++ --ar=x86_64-w64-mingw32-gcc-ar --ranlib=x86_64-w64-mingw32-gcc-ranlib --nm=x86_64-w64-mingw32-gcc-nm --extra-version=20261118
```

This is a mingw cross-build that ships MSVC-import `.lib` files in `lib/`, so Rust links
against it directly. It is a `--enable-shared` build; all link names are unversioned
(`avcodec.lib`), while the runtime DLLs carry their major version.

### Hardware encoders confirmed present

`hevc_nvenc`, `h264_nvenc`, `hevc_amf`, `h264_amf`, `av1_nvenc` — all report `V....D`.

## DLLs that must ship beside the binary

The built test binary imports exactly these seven FFmpeg DLLs (verified with
`llvm-objdump -p`), which is the list to copy next to `bloop.exe`:

```
avcodec-62.dll
avformat-62.dll
avutil-60.dll
swscale-9.dll
swresample-6.dll
avdevice-62.dll
avfilter-11.dll
```

The first five are the core set the pipeline uses. `avdevice` and `avfilter` are pulled in
because `ffmpeg-next`'s default features enable them; dropping those features would let the
shipping list shrink to five, and that decision belongs to the packaging task, not here.

## Build prerequisites

`ffmpeg-sys-next` generates its bindings with `bindgen` on every build (it has no pregenerated
bindings and bindgen is a non-optional build dependency), so **`libclang.dll` is required to
compile**, independent of FFmpeg itself. Set:

```
LIBCLANG_PATH=C:\Program Files\LLVM\bin
```

Standalone LLVM 23.1.6 (installed with `winget install LLVM.LLVM`), which also puts `clang` on
the machine for future C dependencies. The variable is set at user scope, so a fresh shell has
it without extra setup. Bindgen only parses headers with `libclang`, so any recent LLVM works;
Unity's bundled Emscripten LLVM 17 also served this purpose before the standalone install.

The MSVC linker is used for the final link (Rust's stable-x86_64-pc-windows-msvc toolchain),
so a Visual Studio C++ build tools install must remain present even though FFmpeg itself was
cross-built with mingw.
