#!/bin/bash
# Install for the current user. Does not register a startup service.
set -eu
cd "$(dirname "$0")/.."
bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
desktop="$data/applications/kestrel.desktop"
cargo build --release --locked --target-dir target
install -d "$bin" "$data/applications"
programs=(kestrel kestrel-record kestrel-web kestrel-objects)
stage=$(mktemp -d "$bin/.kestrel.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
for program in "${programs[@]}"; do
    if [[ -d "$bin/$program" ]]; then
        printf 'Cannot install over directory %s\n' "$bin/$program" >&2
        exit 1
    fi
    install -m 755 "target/release/$program" "$stage/$program"
done
for program in "${programs[@]}"; do
    mv -fT "$stage/$program" "$bin/$program"
done
install -Dm644 packaging/kestrel.svg "$data/icons/hicolor/scalable/apps/kestrel.svg"
cat > "$desktop" <<ENTRY
[Desktop Entry]
Type=Application
Name=Kestrel
GenericName=Camera monitor
Comment=Watch cameras and review recordings
Exec="$bin/kestrel"
Icon=kestrel
Terminal=false
Categories=AudioVideo;Video;
Keywords=Camera;CCTV;NVR;RTSP;
StartupWMClass=Kestrel
Actions=Samples;

[Desktop Action Samples]
Name=Play archived samples
Exec="$bin/kestrel" --sample
ENTRY
if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate "$desktop"
fi
if command -v update-desktop-database >/dev/null; then
    update-desktop-database "$data/applications"
fi
