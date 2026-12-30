#!/usr/bin/env bash
set -euo pipefail

APP="$1"
ENTITLEMENTS="$2"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PLIST="$APP/Contents/Info.plist"
HOST_ID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$PLIST")"
VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$PLIST")"
case "$HOST_ID" in
  local.wechat.devifybridge) PRODUCT=AIMyChats; SCHEME=devify ;;
  local.wechat.devifybridge.dev) PRODUCT='AIMyChats Dev'; SCHEME=devify-dev ;;
  *) echo "Unknown AIMyChats share host: $HOST_ID" >&2; exit 1 ;;
esac
[[ "$VERSION" =~ ^[0-9]+(\.[0-9]+){1,2}$ ]]
EXTENSION="$APP/Contents/PlugIns/WeChatShare.appex/Contents"
mkdir -p "$EXTENSION/MacOS"
for locale in en zh-Hans; do
  mkdir -p "$EXTENSION/Resources/$locale.lproj"
  cp "$ROOT/src-tauri/macos/wechat-share/$locale.lproj/Localizable.strings" \
    "$EXTENSION/Resources/$locale.lproj/Localizable.strings"
  plutil -lint "$EXTENSION/Resources/$locale.lproj/Localizable.strings"
done

xcrun --sdk macosx clang -arch "$(uname -m)" -mmacosx-version-min=10.15 \
  -O2 -fobjc-arc -fapplication-extension -framework AppKit -framework Foundation \
  "$ROOT/src-tauri/macos/wechat-share/Receiver.m" -o "$EXTENSION/MacOS/WeChatShare"

cat > "$EXTENSION/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleDisplayName</key><string>$PRODUCT</string>
  <key>CFBundleName</key><string>$PRODUCT</string>
  <key>CFBundleExecutable</key><string>WeChatShare</string>
  <key>CFBundleIdentifier</key><string>$HOST_ID.wechat-share</string>
  <key>CFBundlePackageType</key><string>XPC!</string>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleLocalizations</key><array><string>en</string><string>zh-Hans</string></array>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>10.15</string>
  <key>ShareHostIdentifier</key><string>$HOST_ID</string>
  <key>ShareHostScheme</key><string>$SCHEME</string>
  <key>NSExtension</key><dict>
    <key>NSExtensionPointIdentifier</key><string>com.apple.share-services</string>
    <key>NSExtensionPrincipalClass</key><string>AIMyChatsShareReceiver</string>
    <key>NSExtensionAttributes</key><dict>
      <key>NSExtensionActivationRule</key>
      <string>SUBQUERY(extensionItems, \$item, SUBQUERY(\$item.attachments, \$a, ANY \$a.registeredTypeIdentifiers UTI-CONFORMS-TO "public.zip-archive" OR ANY \$a.registeredTypeIdentifiers UTI-CONFORMS-TO "public.file-url").@count == 1).@count == 1</string>
    </dict>
  </dict>
</dict></plist>
PLIST

# The existing non-App-Store signing identity has no Apple team ID. Grant the
# sandbox only this variant's inbox, not the host app's data or network access.
cat > "$ENTITLEMENTS" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>com.apple.security.app-sandbox</key><true/>
  <key>com.apple.security.files.user-selected.read-only</key><true/>
  <key>com.apple.security.temporary-exception.files.home-relative-path.read-write</key>
  <array><string>/Library/Application Support/$HOST_ID.share-inbox/</string></array>
</dict></plist>
PLIST
plutil -lint "$EXTENSION/Info.plist" "$ENTITLEMENTS"
