#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
APP_NAME="TokiyoFall"
BUNDLE_DIR="$ROOT_DIR/dist/${APP_NAME}.app"
CONTENTS_DIR="$BUNDLE_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RES_DIR="$CONTENTS_DIR/Resources"
ARCH_TARGET="$(uname -m)-apple-macosx12.0"

echo "[1/5] Building Rust core binary (release)..."
cd "$ROOT_DIR"
cargo build --release --offline --bin tokiyofall

echo "[2/5] Assembling ${APP_NAME}.app bundle..."
rm -rf "$BUNDLE_DIR"
mkdir -p "$MACOS_DIR" "$RES_DIR"
cp "$ROOT_DIR/target/release/tokiyofall" "$MACOS_DIR/tokiyofall-core"
cp "$ROOT_DIR/apps/macos/ui/index.html" "$RES_DIR/index.html"
cp "$ROOT_DIR/config/default.toml" "$RES_DIR/default.toml"

echo "[3/5] Generating TokiyoFall glowing orb AppIcon.icns..."
swift -target "$ARCH_TARGET" -module-cache-path /tmp/tokiyofall-swift-cache - "$RES_DIR/AppIcon.icns" <<'SWIFT'
import AppKit

let outPath = CommandLine.arguments[1]

func renderPng(px: Int) -> Data? {
    let size = CGFloat(px)
    let cs = CGColorSpaceCreateDeviceRGB()
    guard let ctx = CGContext(
        data: nil, width: px, height: px, bitsPerComponent: 8, bytesPerRow: 0,
        space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else { return nil }

    let inset = size * 0.04
    let corner = size * 0.21
    let rect = CGRect(x: 0, y: 0, width: size, height: size).insetBy(dx: inset, dy: inset)
    let path = CGPath(roundedRect: rect, cornerWidth: corner, cornerHeight: corner, transform: nil)
    ctx.addPath(path)
    ctx.setFillColor(red: 0.06, green: 0.07, blue: 0.13, alpha: 1.0)
    ctx.fillPath()

    let center = CGPoint(x: size / 2, y: size / 2)
    let colors = [
        CGColor(red: 0.24, green: 0.90, blue: 1.00, alpha: 0.98),
        CGColor(red: 0.61, green: 0.42, blue: 1.00, alpha: 0.85),
        CGColor(red: 1.00, green: 0.36, blue: 0.66, alpha: 0.60),
        CGColor(red: 0.06, green: 0.07, blue: 0.13, alpha: 0.00),
    ] as CFArray
    let locs: [CGFloat] = [0.0, 0.45, 0.72, 1.0]
    if let grad = CGGradient(colorsSpace: cs, colors: colors, locations: locs) {
        ctx.drawRadialGradient(grad, startCenter: center, startRadius: size * 0.02, endCenter: center, endRadius: size * 0.41, options: [])
    }
    guard let cgImg = ctx.makeImage() else { return nil }
    return NSBitmapImageRep(cgImage: cgImg).representation(using: .png, properties: [:])
}

// Standard Apple .icns PNG icon types
let specs: [(String, Int)] = [
    ("ic11", 32),
    ("ic12", 64),
    ("ic07", 128),
    ("ic13", 256),
    ("ic08", 256),
    ("ic14", 512),
    ("ic09", 512),
    ("ic10", 1024),
]

var body = Data()
for (tag, px) in specs {
    guard let png = renderPng(px: px) else { continue }
    body.append(contentsOf: tag.utf8)
    var chunkLen = UInt32(8 + png.count).bigEndian
    body.append(Data(bytes: &chunkLen, count: 4))
    body.append(png)
}

var icns = Data("icns".utf8)
var totalLen = UInt32(8 + body.count).bigEndian
icns.append(Data(bytes: &totalLen, count: 4))
icns.append(body)
try icns.write(to: URL(fileURLWithPath: outPath))
SWIFT

cat > "$CONTENTS_DIR/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>TokiyoFall</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>com.tokiyofall.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>TokiyoFall</string>
  <key>CFBundleDisplayName</key>
  <string>TokiyoFall</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>12.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSMicrophoneUsageDescription</key>
  <string>TokiyoFall uses the microphone for hands-free Siri-style voice commands.</string>
  <key>NSSpeechRecognitionUsageDescription</key>
  <string>TokiyoFall transcribes your spoken commands locally with macOS Speech Recognition.</string>
  <key>NSAppleEventsUsageDescription</key>
  <string>TokiyoFall automates desktop apps and clicks elements on your behalf.</string>
</dict>
</plist>
PLIST

echo "[4/5] Compiling macOS Siri AppKit host (Swift)..."
swiftc -target "$ARCH_TARGET" -O \
  -module-cache-path /tmp/tokiyofall-swift-cache \
  -framework AppKit \
  -framework WebKit \
  -framework AVFoundation \
  -framework Speech \
  -framework Carbon \
  "$ROOT_DIR/apps/macos/TokiyoFallApp.swift" \
  -o "$MACOS_DIR/TokiyoFall"

echo "[5/5] Signing ${APP_NAME}.app..."

# Use a stable local signing identity instead of ad-hoc signing.
# macOS TCC (Screen Recording / Accessibility / Microphone / Speech) keys grants
# to the code signature; ad-hoc signatures change on every rebuild and silently
# wipe those grants.
SIGN_DIR="$HOME/Library/Application Support/tokiyofall/signing"
SIGN_KC="$SIGN_DIR/tokiyofall-signing.keychain-db"
SIGN_PASS="tokiyofall-local-signing"
SIGN_ID="TokiyoFall Local Dev"

ensure_signing_identity() {
  mkdir -p "$SIGN_DIR"
  chmod 700 "$SIGN_DIR"
  if [ ! -f "$SIGN_KC" ]; then
    security create-keychain -p "$SIGN_PASS" "$SIGN_KC" >/dev/null 2>&1 || return 1
  fi
  security unlock-keychain -p "$SIGN_PASS" "$SIGN_KC" >/dev/null 2>&1 || true
  security set-keychain-settings -lut 21600 "$SIGN_KC" >/dev/null 2>&1 || true

  # codesign only finds the identity when the keychain is in the user's search list.
  if ! security list-keychains -d user | grep -qF "$SIGN_KC"; then
    local existing
    existing=$(security list-keychains -d user | sed 's/^[[:space:]]*"//; s/"$//' | tr '\n' ' ')
    # shellcheck disable=SC2086
    security list-keychains -d user -s "$SIGN_KC" $existing >/dev/null 2>&1 || true
  fi

  if ! security find-identity -v -p codesigning "$SIGN_KC" 2>/dev/null | grep -qF "$SIGN_ID"; then
    if [ ! -f "$SIGN_DIR/cert.pem" ] || [ ! -f "$SIGN_DIR/key.pem" ]; then
      cat > "$SIGN_DIR/cert.cnf" <<'EOF'
[req]
distinguished_name=dn
x509_extensions=ext
prompt=no
[dn]
CN=TokiyoFall Local Dev
[ext]
keyUsage=critical,digitalSignature
extendedKeyUsage=critical,codeSigning
basicConstraints=critical,CA:FALSE
EOF
      openssl req -x509 -newkey rsa:2048 -nodes \
        -keyout "$SIGN_DIR/key.pem" -out "$SIGN_DIR/cert.pem" \
        -days 3650 -config "$SIGN_DIR/cert.cnf" >/dev/null 2>&1 || return 1
      chmod 600 "$SIGN_DIR/key.pem"
    fi
    openssl pkcs12 -export -legacy -inkey "$SIGN_DIR/key.pem" -in "$SIGN_DIR/cert.pem" \
      -out "$SIGN_DIR/id.p12" -passout pass:"$SIGN_PASS" -name "$SIGN_ID" >/dev/null 2>&1 \
      || openssl pkcs12 -export -inkey "$SIGN_DIR/key.pem" -in "$SIGN_DIR/cert.pem" \
        -out "$SIGN_DIR/id.p12" -passout pass:"$SIGN_PASS" -name "$SIGN_ID" >/dev/null 2>&1 || return 1
    security import "$SIGN_DIR/id.p12" -k "$SIGN_KC" -P "$SIGN_PASS" \
      -T /usr/bin/codesign -T /usr/bin/security -A >/dev/null 2>&1 || true
    if ! security find-identity -v -p codesigning "$SIGN_KC" 2>/dev/null | grep -qF "$SIGN_ID"; then
      security add-trusted-cert -r trustRoot -p codeSign -k "$SIGN_KC" "$SIGN_DIR/cert.pem" >/dev/null 2>&1 || true
    fi
  fi
  security unlock-keychain -p "$SIGN_PASS" "$SIGN_KC" >/dev/null 2>&1 || true
  security find-identity -v -p codesigning "$SIGN_KC" 2>/dev/null | grep -qF "$SIGN_ID"
}

if ensure_signing_identity; then
  codesign --force --deep --sign "$SIGN_ID" "$BUNDLE_DIR"
  echo "    Signed with stable local identity \"$SIGN_ID\" (permissions survive rebuilds)."
else
  echo "    WARNING: local signing identity unavailable; falling back to ad-hoc signature."
  echo "    macOS will require permissions again after each rebuild."
  codesign --force --deep --sign - "$BUNDLE_DIR"
fi

codesign --verify --deep --strict "$BUNDLE_DIR"

echo "Built bundle at: $BUNDLE_DIR"
