#!/bin/bash

set -e

# Package name
APP_NAME="chatty"
IDENTIFIER="com.chatty"

# Extract version from Cargo.toml (single source of truth)
VERSION=$(grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)".*/\1/')
if [ -z "$VERSION" ]; then
    echo "Error: Could not extract version from Cargo.toml"
    exit 1
fi

RELEASE_DIR="target/release"
APP_BUNDLE="${APP_NAME}.app"
CONTENTS_DIR="${APP_BUNDLE}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

echo "Creating macOS application bundle for ${APP_NAME} v${VERSION}..."

# Check if binary exists
if [ ! -f "${RELEASE_DIR}/${APP_NAME}" ]; then
    echo "Error: Binary not found at ${RELEASE_DIR}/${APP_NAME}"
    echo "Please run 'cargo build --release' first"
    exit 1
fi

# Clean up any existing bundle
rm -rf "${APP_BUNDLE}"

# Create bundle structure
mkdir -p "${MACOS_DIR}"
mkdir -p "${RESOURCES_DIR}"

# Copy binaries
cp "${RELEASE_DIR}/${APP_NAME}" "${MACOS_DIR}/${APP_NAME}"
chmod +x "${MACOS_DIR}/${APP_NAME}"

# Copy pdfium dynamic library into Frameworks (required for PDF support)
FRAMEWORKS_DIR="${CONTENTS_DIR}/Frameworks"
mkdir -p "${FRAMEWORKS_DIR}"
PDFIUM_SRC=""
for candidate in crates/chatty-core/libs/lib/libpdfium.dylib crates/chatty-gpui/libs/lib/libpdfium.dylib; do
    if [ -f "$candidate" ]; then
        PDFIUM_SRC="$candidate"
        break
    fi
done
if [ -n "$PDFIUM_SRC" ]; then
    cp "$PDFIUM_SRC" "${FRAMEWORKS_DIR}/libpdfium.dylib"
    echo "Bundled libpdfium.dylib from ${PDFIUM_SRC}"
else
    echo "Error: libpdfium.dylib not found in expected locations:" >&2
    echo "  crates/chatty-core/libs/lib/libpdfium.dylib" >&2
    echo "  crates/chatty-gpui/libs/lib/libpdfium.dylib" >&2
    echo "Run 'cargo build --release' first to download the pdfium library." >&2
    exit 1
fi

# Copy chatty-tui CLI binary if available
if [ -f "${RELEASE_DIR}/chatty-tui" ]; then
    cp "${RELEASE_DIR}/chatty-tui" "${MACOS_DIR}/chatty-tui"
    chmod +x "${MACOS_DIR}/chatty-tui"
    echo "chatty-tui CLI bundled in app"
fi

# Copy icon if available
if [ -f "assets/app_icon/icon.icns" ]; then
    cp "assets/app_icon/icon.icns" "${RESOURCES_DIR}/"
fi

# Copy themes if available
if [ -d "themes" ]; then
    mkdir -p "${RESOURCES_DIR}/themes"
    cp themes/*.json "${RESOURCES_DIR}/themes/" 2>/dev/null || true
fi

# Create Info.plist
cat > "${CONTENTS_DIR}/Info.plist" << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>${APP_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>${IDENTIFIER}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleIconFile</key>
    <string>icon</string>
    <key>LSMinimumSystemVersion</key>
    <string>10.13</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
EOF

echo "macOS application bundle created successfully: ${APP_BUNDLE}"

# Code signing configuration
# Set SIGNING_IDENTITY to your certificate name or use "-" for ad-hoc signing
# To find your certificate: security find-identity -v -p codesigning
SIGNING_IDENTITY="${SIGNING_IDENTITY:--}"

if [ "$SIGNING_IDENTITY" = "-" ]; then
    echo "Applying ad-hoc code signature..."
    codesign -s - --force --deep "${APP_BUNDLE}"
else
    echo "Applying code signature with identity: ${SIGNING_IDENTITY}"
    # Sign with hardened runtime and timestamp for notarization compatibility
    # Note: --deep is deprecated; sign nested components individually first,
    # then sign the app bundle itself.
    # Sign pdfium framework library if bundled
    if [ -f "${FRAMEWORKS_DIR}/libpdfium.dylib" ]; then
        codesign --sign "${SIGNING_IDENTITY}" \
            --force \
            --options runtime \
            --timestamp \
            "${FRAMEWORKS_DIR}/libpdfium.dylib"
    fi
    codesign --sign "${SIGNING_IDENTITY}" \
        --force \
        --options runtime \
        --timestamp \
        "${MACOS_DIR}/${APP_NAME}"
    # Sign chatty-tui CLI binary if bundled
    if [ -f "${MACOS_DIR}/chatty-tui" ]; then
        codesign --sign "${SIGNING_IDENTITY}" \
            --force \
            --options runtime \
            --timestamp \
            "${MACOS_DIR}/chatty-tui"
    fi
    codesign --sign "${SIGNING_IDENTITY}" \
        --force \
        --options runtime \
        --timestamp \
        "${APP_BUNDLE}"

    # Verify signature
    codesign --verify --verbose "${APP_BUNDLE}"
    # Note: spctl will reject unnotarized apps, so we allow it to fail here
    spctl --assess --verbose "${APP_BUNDLE}" || echo "⚠️  App not yet notarized (will be notarized below)"
fi

# Create DMG for distribution
# Use simplified naming convention for auto-updater: chatty-macos-{arch}.dmg
# Map arm64 -> aarch64 to match Rust's arch convention
ARCH=$(uname -m)
if [ "$ARCH" = "arm64" ]; then
    ARCH="aarch64"
fi
DMG_NAME="${APP_NAME}-macos-${ARCH}.dmg"
echo "Creating DMG: ${DMG_NAME}..."

# Stage the DMG contents: app bundle + symlink to /Applications for drag-and-drop install
DMG_STAGING=$(mktemp -d)
cp -r "${APP_BUNDLE}" "${DMG_STAGING}/"
ln -s /Applications "${DMG_STAGING}/Applications"

# `hdiutil create` fails or hangs now and then on CI runners (the release of
# v0.9.15 lost its macOS build to it, twice). Show its own error, give each
# try five minutes, and try three times before giving up.
create_dmg() {
    hdiutil create -volname "${APP_NAME}" -srcfolder "${DMG_STAGING}" -ov -format UDZO "${DMG_NAME}" &
    local pid=$!
    ( sleep "${DMG_TIMEOUT:-300}"; kill -9 "$pid" 2>/dev/null ) >/dev/null 2>&1 &
    local watchdog=$!
    local status=0
    wait "$pid" || status=$?
    # The watchdog's own `sleep` too, or it holds the step's output open.
    pkill -P "$watchdog" 2>/dev/null || true
    kill "$watchdog" 2>/dev/null || true
    wait "$watchdog" 2>/dev/null || true
    return "$status"
}

dmg_created=0
for attempt in 1 2 3; do
    rm -f "${DMG_NAME}"
    if create_dmg && [ -f "${DMG_NAME}" ]; then
        dmg_created=1
        break
    fi
    echo "hdiutil create failed (attempt ${attempt} of 3)" >&2
    hdiutil info 2>&1 | tail -20 >&2 || true
    sleep 15
done

if [ "$dmg_created" != 1 ]; then
    # A release cannot be notarized or published without the DMG: stop here
    # rather than submit a file that is not there.
    if [ "$SIGNING_IDENTITY" != "-" ] && [ -n "$NOTARIZE_APPLE_ID" ] && [ -n "$NOTARIZE_TEAM_ID" ]; then
        echo "Error: could not create ${DMG_NAME}" >&2
        rm -rf "${DMG_STAGING}"
        exit 1
    fi
    echo "Note: DMG creation skipped (hdiutil failed)"
    echo "You can create a DMG manually with:"
    echo "  hdiutil create -volname ${APP_NAME} -srcfolder ${APP_BUNDLE} -ov -format UDZO ${DMG_NAME}"
fi

rm -rf "${DMG_STAGING}"

# Optional: Notarization (requires NOTARIZE_APPLE_ID and NOTARIZE_TEAM_ID env vars)
if [ "$dmg_created" = 1 ] && [ "$SIGNING_IDENTITY" != "-" ] && [ -n "$NOTARIZE_APPLE_ID" ] && [ -n "$NOTARIZE_TEAM_ID" ]; then
    echo "Submitting for notarization..."
    # Sign the DMG as well
    codesign --sign "${SIGNING_IDENTITY}" --timestamp "${DMG_NAME}"

    # Submit for notarization
    # Supports two modes:
    # - Local: uses keychain profile stored with: xcrun notarytool store-credentials "AC_PASSWORD" ...
    # - CI: uses NOTARIZE_PASSWORD env var directly (for ephemeral runners)
    if [ -n "$NOTARIZE_PASSWORD" ]; then
        xcrun notarytool submit "${DMG_NAME}" \
            --apple-id "${NOTARIZE_APPLE_ID}" \
            --team-id "${NOTARIZE_TEAM_ID}" \
            --password "${NOTARIZE_PASSWORD}" \
            --wait \
            --timeout 3600
    else
        xcrun notarytool submit "${DMG_NAME}" \
            --keychain-profile "AC_PASSWORD" \
            --wait \
            --timeout 3600
    fi

    # Staple the notarization ticket
    xcrun stapler staple "${DMG_NAME}"
    echo "✅ Notarization complete"
else
    if [ "$SIGNING_IDENTITY" != "-" ]; then
        echo "ℹ️  Notarization skipped (set NOTARIZE_APPLE_ID and NOTARIZE_TEAM_ID to enable)"
    fi
fi
