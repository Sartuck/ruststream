#!/bin/bash
# Build rust/target/macos/RustStream.app with libmpv and its dependencies inside.
# Needs: brew install mpv dylibbundler librsvg
set -euo pipefail
cd "$(dirname "$0")/../.."

cargo build --release --locked -p ruststream-desktop

out=target/macos
app=$out/RustStream.app
frameworks=$app/Contents/Frameworks
rm -rf "$out"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$frameworks" "$out/RustStream.iconset"

cp target/release/ruststream-desktop "$app/Contents/MacOS/RustStream"
cp ../LICENSE "$app/Contents/Resources/"

for size in 16 32 128 256 512; do
    rsvg-convert -w $size -h $size ../logo.svg -o "$out/RustStream.iconset/icon_${size}x${size}.png"
    rsvg-convert -w $((size * 2)) -h $((size * 2)) ../logo.svg -o "$out/RustStream.iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$out/RustStream.iconset" -o "$app/Contents/Resources/RustStream.icns"

cp -L "$(brew --prefix mpv)/lib/libmpv.2.dylib" "$frameworks/"
chmod u+w "$frameworks/libmpv.2.dylib"
# stdin is closed because dylibbundler asks for a folder when it cannot find a library.
dylibbundler -b -of -x "$frameworks/libmpv.2.dylib" -d "$frameworks" -p @executable_path/../Frameworks/ </dev/null

install_name_tool -id @executable_path/../Frameworks/libmpv.2.dylib "$frameworks/libmpv.2.dylib"
# dylibbundler can add its rpath twice, which macOS refuses to load. Nothing uses it: see the check below.
for lib in "$frameworks"/*; do
    while install_name_tool -delete_rpath @executable_path/../Frameworks/ "$lib" 2>/dev/null; do :; done
done

# Homebrew's libraries only run on the macOS version they were built for, or newer.
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>RustStream</string>
    <key>CFBundleIdentifier</key><string>io.github.sartuck.ruststream</string>
    <key>CFBundleExecutable</key><string>RustStream</string>
    <key>CFBundleIconFile</key><string>RustStream</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>$(sw_vers -productVersion | cut -d. -f1).0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist"

# Apple Silicon refuses unsigned code. "-" is an ad-hoc signature: no Apple account, no notarization.
codesign --force --sign - "$frameworks"/*
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"

if otool -L "$app/Contents/MacOS/RustStream" "$frameworks"/* | grep -E '^[[:space:]]+(/opt/homebrew|/usr/local|@rpath|@loader_path)'; then
    echo "error: the libraries above are not inside the app" >&2
    exit 1
fi

rm -r "$out/RustStream.iconset"
ditto -c -k --keepParent "$app" "$out/RustStream-macos-$(uname -m).zip"
echo "Built rust/$app"
