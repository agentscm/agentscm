#!/usr/bin/env bash
set -euo pipefail

# Packages a native macOS AgentSCM.app bundle (LSUIElement=true, no Dock icon,
# actool-compiled Assets.car + AppIcon.icns, agentscm:// URL scheme, staged atomic swap).
#
# Usage:
#   ./engine/tools/build-macos-app.sh [--release] [--binary PATH] [--output PATH/AgentSCM.app]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENGINE_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
OUTPUT="$ENGINE_DIR/target/AgentSCM.app"
BINARY=""
PROFILE="debug"
SIGN_IDENTITY="${AGENTSCM_CODESIGN_IDENTITY:--}"
MIN_MACOS="13.0"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release)
            PROFILE="release"
            shift
            ;;
        --binary)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "error: --binary requires a path argument" >&2
                exit 2
            fi
            BINARY="$2"
            shift 2
            ;;
        --output)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "error: --output requires a path argument" >&2
                exit 2
            fi
            OUTPUT="$2"
            shift 2
            ;;
        -h|--help)
            sed -n '3,9p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2
            ;;
    esac
done

if [[ -z "$OUTPUT" || "$OUTPUT" == "/" || "$OUTPUT" != *.app ]]; then
    echo "error: --output must be a non-root path ending in .app (got: '$OUTPUT')" >&2
    exit 1
fi

if [[ -z "$BINARY" ]]; then
    if [[ "$PROFILE" == "release" ]]; then
        (cd "$ENGINE_DIR" && cargo build --locked --release --bin agentscm)
        BINARY="$ENGINE_DIR/target/release/agentscm"
    else
        (cd "$ENGINE_DIR" && cargo build --locked --bin agentscm)
        BINARY="$ENGINE_DIR/target/debug/agentscm"
    fi
fi

if [[ ! -x "$BINARY" ]]; then
    echo "error: executable not found at $BINARY" >&2
    exit 1
fi

VERSION="$(awk -F'"' '/^version = / { print $2; exit }' "$ENGINE_DIR/Cargo.toml")"
VERSION="${VERSION:-0.17.0}"
ARCH="$(uname -m)"

# Stage everything in a private temp dir so FSEvents / iconservicesagent never
# inspects a half-built bundle in /Applications (preventing blueprint icon caching).
STAGE_DIR="$(mktemp -d)"
TMP_SWAP=""
trap 'rm -rf "$STAGE_DIR" "${TMP_SWAP:-}"' EXIT
STAGE_APP="$STAGE_DIR/AgentSCM.app"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"

cp "$BINARY" "$STAGE_APP/Contents/MacOS/agentscm"
chmod 755 "$STAGE_APP/Contents/MacOS/agentscm"

SWIFT_UI_SRC="$SCRIPT_DIR/macos-sentinel/AgentSCMSentinelApp.swift"
BUNDLE_EXEC="agentscm"
if [[ -f "$SWIFT_UI_SRC" ]] && command -v swiftc >/dev/null 2>&1; then
    swiftc -O -swift-version 6 -warnings-as-errors \
        -target "${ARCH}-apple-macosx${MIN_MACOS}" \
        -parse-as-library "$SWIFT_UI_SRC" \
        -framework SwiftUI -framework AppKit -framework ServiceManagement -framework UserNotifications \
        -o "$STAGE_APP/Contents/MacOS/AgentSCM-Sentinel"
    chmod 755 "$STAGE_APP/Contents/MacOS/AgentSCM-Sentinel"
    BUNDLE_EXEC="AgentSCM-Sentinel"
fi

# Render vector icons and compile an Xcode Asset Catalog (Assets.car + AppIcon.icns)
# so macOS 26 Tahoe Finder, Launchpad, Spotlight, and Notification Center resolve the icon cleanly.
ICON_SVG="$SCRIPT_DIR/assets/agentscm-app-icon.svg"
ICON_RENDERER="$SCRIPT_DIR/render-macos-icon.swift"
ICON_PLIST_ENTRIES=""
if [[ -f "$ICON_SVG" && -f "$ICON_RENDERER" ]] && command -v swift >/dev/null 2>&1 && command -v sips >/dev/null 2>&1; then
    BASE_PNG="$STAGE_DIR/icon_1024.png"
    swift "$ICON_RENDERER" "$ICON_SVG" "$BASE_PNG"
    swift "$ICON_RENDERER" --menubar "$ICON_SVG" "$STAGE_APP/Contents/Resources/MenuBarIcon@2x.png"
    sips -s dpiWidth 144 -s dpiHeight 144 "$STAGE_APP/Contents/Resources/MenuBarIcon@2x.png" >/dev/null
    sips -z 18 18 "$STAGE_APP/Contents/Resources/MenuBarIcon@2x.png" --out "$STAGE_APP/Contents/Resources/MenuBarIcon.png" >/dev/null

    if command -v xcrun >/dev/null 2>&1 && xcrun --find actool >/dev/null 2>&1; then
        XCASSETS="$STAGE_DIR/Assets.xcassets"
        APPICONSET="$XCASSETS/AppIcon.appiconset"
        mkdir -p "$APPICONSET"
        cat > "$XCASSETS/Contents.json" <<'JSON'
{ "info": { "author": "xcode", "version": 1 } }
JSON
        for sz in 16 32 128 256 512; do
            sips -z "$sz" "$sz" "$BASE_PNG" --out "$APPICONSET/icon_${sz}x${sz}.png" >/dev/null
            sz2=$((sz * 2))
            sips -z "$sz2" "$sz2" "$BASE_PNG" --out "$APPICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
        done
        cat > "$APPICONSET/Contents.json" <<'JSON'
{
  "images": [
    { "filename": "icon_16x16.png", "idiom": "mac", "scale": "1x", "size": "16x16" },
    { "filename": "icon_16x16@2x.png", "idiom": "mac", "scale": "2x", "size": "16x16" },
    { "filename": "icon_32x32.png", "idiom": "mac", "scale": "1x", "size": "32x32" },
    { "filename": "icon_32x32@2x.png", "idiom": "mac", "scale": "2x", "size": "32x32" },
    { "filename": "icon_128x128.png", "idiom": "mac", "scale": "1x", "size": "128x128" },
    { "filename": "icon_128x128@2x.png", "idiom": "mac", "scale": "2x", "size": "128x128" },
    { "filename": "icon_256x256.png", "idiom": "mac", "scale": "1x", "size": "256x256" },
    { "filename": "icon_256x256@2x.png", "idiom": "mac", "scale": "2x", "size": "256x256" },
    { "filename": "icon_512x512.png", "idiom": "mac", "scale": "1x", "size": "512x512" },
    { "filename": "icon_512x512@2x.png", "idiom": "mac", "scale": "2x", "size": "512x512" }
  ],
  "info": { "author": "xcode", "version": 1 }
}
JSON
        xcrun actool --compile "$STAGE_APP/Contents/Resources" \
            --platform macosx \
            --minimum-deployment-target "$MIN_MACOS" \
            --app-icon AppIcon \
            --output-partial-info-plist "$STAGE_DIR/assetcatalog.plist" \
            "$XCASSETS" >/dev/null
        ICON_PLIST_ENTRIES=$'    <key>CFBundleIconFile</key>\n    <string>AppIcon</string>\n    <key>CFBundleIconName</key>\n    <string>AppIcon</string>'
    elif command -v iconutil >/dev/null 2>&1; then
        ICONSET="$STAGE_DIR/AppIcon.iconset"
        mkdir -p "$ICONSET"
        for sz in 16 32 128 256 512; do
            sips -z "$sz" "$sz" "$BASE_PNG" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
            sz2=$((sz * 2))
            sips -z "$sz2" "$sz2" "$BASE_PNG" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
        done
        iconutil -c icns "$ICONSET" -o "$STAGE_APP/Contents/Resources/AppIcon.icns"
        ICON_PLIST_ENTRIES=$'    <key>CFBundleIconFile</key>\n    <string>AppIcon</string>'
    fi
fi

cat > "$STAGE_APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>AgentSCM</string>
    <key>CFBundleExecutable</key>
    <string>${BUNDLE_EXEC}</string>
${ICON_PLIST_ENTRIES}
    <key>CFBundleIdentifier</key>
    <string>dev.agentscm.sentinel</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>AgentSCM</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MIN_MACOS}</string>
    <key>LSMultipleInstancesProhibited</key>
    <true/>
    <key>LSUIElement</key>
    <true/>
    <key>LSEnvironment</key>
    <dict>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    </dict>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSAppleEventsUsageDescription</key>
    <string>AgentSCM opens Terminal when interactive setup is needed.</string>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeRole</key>
            <string>Viewer</string>
            <key>CFBundleURLName</key>
            <string>dev.agentscm.sentinel.uri</string>
            <key>CFBundleURLSchemes</key>
            <array>
                <string>agentscm</string>
            </array>
        </dict>
    </array>
</dict>
</plist>
EOF

# Sign inner Mach-O executables first, then the outer bundle (never --deep).
if command -v codesign >/dev/null 2>&1; then
    codesign --force --sign "$SIGN_IDENTITY" "$STAGE_APP/Contents/MacOS/agentscm"
    if [[ "$BUNDLE_EXEC" != "agentscm" ]]; then
        codesign --force --sign "$SIGN_IDENTITY" "$STAGE_APP/Contents/MacOS/$BUNDLE_EXEC"
    fi
    codesign --force --sign "$SIGN_IDENTITY" "$STAGE_APP"
fi

touch "$STAGE_APP"

# Atomically install the completed, signed bundle into $OUTPUT.
OUT_PARENT="$(dirname "$OUTPUT")"
mkdir -p "$OUT_PARENT"
TMP_SWAP="$OUT_PARENT/.AgentSCM.app.staging.$$"
rm -rf "$TMP_SWAP"
ditto "$STAGE_APP" "$TMP_SWAP"
rm -rf "$OUTPUT"
mv "$TMP_SWAP" "$OUTPUT"
touch "$OUTPUT"

LSREG="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [[ -x "$LSREG" ]]; then
    "$LSREG" -f -R -trusted "$OUTPUT" >/dev/null 2>&1 || true
fi

echo "Built $OUTPUT (version $VERSION, exec $BUNDLE_EXEC)"
echo "Launch with: open \"$OUTPUT\""
