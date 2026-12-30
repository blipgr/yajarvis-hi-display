#!/bin/sh
# Сборка плагина для обеих архитектур Станций: jarvis-plugin-arm64.zip и jarvis-plugin-armv7.zip.
set -eu
cd "$(dirname "$0")"
: "${ZIG:=zig}"
ZIG=$(command -v "$ZIG")
export ZIG
tools="$PWD/target/zig-tools"
out="$PWD/dist"
mkdir -p "$tools" "$out"

cat > "$tools/cc" <<'EOF'
#!/bin/sh
original=$#
while [ "$original" -gt 0 ]; do
    case "$1" in --target=*|-mfix-cortex-a53-843419) ;; *) set -- "$@" "$1" ;; esac
    shift
    original=$((original - 1))
done
exec "$ZIG" cc -target "$JARVIS_ZIG_TARGET" ${JARVIS_ZIG_CPU:+-mcpu="$JARVIS_ZIG_CPU"} "$@"
EOF
printf '#!/bin/sh\nexec "$ZIG" ar "$@"\n' > "$tools/ar"
chmod +x "$tools/cc" "$tools/ar"

for arch in ${PLUGIN_ARCHES:-arm64 armv7}; do
    case "$arch" in
        arm64)
            target=aarch64-unknown-linux-musl
            export JARVIS_ZIG_TARGET=aarch64-linux-musl JARVIS_ZIG_CPU=
            ;;
        armv7)
            target=armv7-unknown-linux-musleabihf
            export JARVIS_ZIG_TARGET=arm-linux-musleabihf JARVIS_ZIG_CPU=cortex_a7
            ;;
        *) echo "Unknown architecture: $arch" >&2; exit 1 ;;
    esac
    env_target=$(printf '%s' "$target" | tr - _)
    env_target_upper=$(printf '%s' "$env_target" | tr '[:lower:]' '[:upper:]')
    export "CARGO_TARGET_${env_target_upper}_LINKER=$tools/cc"
    export "CC_$env_target=$tools/cc" "AR_$env_target=$tools/ar"
    cargo build --release --target "$target"
    python3 - "$arch" "target/$target/release/hi-display" "$out/jarvis-plugin-$arch.zip" <<'EOF'
import json, sys, zipfile
arch, binary, path = sys.argv[1:]
manifest = json.load(open("plugin.json", encoding="utf-8"))
manifest["arch"] = arch
with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as package:
    package.writestr("plugin.json", json.dumps(manifest, ensure_ascii=False, indent=2))
    package.write(binary, manifest["main"])
EOF
done
(cd "$out" && sha256sum jarvis-plugin-*.zip > SHA256SUMS)
