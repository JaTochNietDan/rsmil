"""Assemble the native files needed by the macOS playback profile."""
import hashlib
import json
import plistlib
import platform
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

if platform.system() != "Darwin":
    raise SystemExit("Build this package on macOS.")


def output(*args):
    return subprocess.check_output(args, text=True).strip()


good = Path(output("mise", "where", "conda:gst-plugins-good"))
bad = Path(output("mise", "where", "conda:gst-plugins-bad"))
subprocess.run(["cargo", "build", "--release", "--locked"], check=True)
distribution = Path(tempfile.mkdtemp(prefix="rsmil-macos-", dir="target"))
app = distribution / "RSMIL Player.app" / "Contents"
bundle = app / "MacOS"
lib = bundle / "lib"
plugins = lib / "gstreamer-1.0"
plugins.mkdir(parents=True)
sources = {}
inventory = []
plugin_metadata = []


def copy_native(src, dest):
    if dest in sources:
        return
    sources[dest] = src
    shutil.copy2(src, dest)
    for line in output("otool", "-L", src).splitlines()[1:]:
        dependency = line.strip().split(" (compatibility")[0]
        if dependency.startswith(("/usr/lib/", "/System/Library/")):
            continue
        if not dependency.startswith("@rpath/"):
            raise RuntimeError(f"Unresolved dependency {dependency} in {src}")
        name = dependency.removeprefix("@rpath/")
        if name == src.name:
            continue
        path = next((root / "lib" / name for root in (good, bad)
                     if (root / "lib" / name).is_file()), None)
        if path is None:
            raise RuntimeError(f"Missing {name} required by {src}")
        copy_native(path, lib / name)


def add_plugins(prefix, names):
    for name in names.split():
        filename = f"libgst{name}.dylib"
        source = prefix / "lib/gstreamer-1.0" / filename
        details = output(prefix / "bin/gst-inspect-1.0", "--plugin", source)
        fields = {}
        for key in ("Name", "Version", "License", "Source module"):
            match = re.search(r"^  " + key + r"  +(.+)$", details, re.MULTILINE)
            if not match:
                raise RuntimeError(f"Missing {key} metadata for {name}")
            fields[key] = match.group(1).strip()
        if fields["License"] not in {"LGPL", "MIT/X11", "BSD"}:
            raise RuntimeError(f"Review license before adding plugin {name}: {fields['License']}")
        plugin_metadata.append(fields)
        copy_native(source, plugins / filename)


copy_native(Path("target/release/rsmil"), bundle / "rsmil-bin")
add_plugins(good, """app coreelements typefindfunctions playback autodetect
    audioconvert audioresample volume audioparsers osxaudio osxvideo opengl
    videoconvertscale videofilter deinterlace matroska vpx jpeg png isomp4 wavparse opus vorbis ogg
    imagefreeze soup""")
add_plugins(bad, "applemedia videoparsersbad")
# The Soup plugin and GIO load their HTTP and TLS implementations at runtime.
copy_native(good / "lib/libsoup-3.0.0.dylib", lib / "libsoup-3.0.0.dylib")
gio = lib / "gio/modules"
gio.mkdir(parents=True)
copy_native(good / "lib/gio/modules/libgioopenssl.so", gio / "libgioopenssl.so")
shutil.copy2(good / "ssl/cacert.pem", bundle / "cacert.pem")
scanner = "gst-plugin-scanner"
copy_native(good / "libexec/gstreamer-1.0" / scanner, bundle / scanner)
for binary in [bundle / "rsmil-bin", bundle / scanner]:
    subprocess.run(["install_name_tool", "-add_rpath", "@executable_path/lib", binary], check=True)
    subprocess.run(["codesign", "--force", "--sign", "-", binary], check=True)

launcher = bundle / "rsmil"
launcher.write_text('''#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
export DYLD_FALLBACK_LIBRARY_PATH="$root/lib${DYLD_FALLBACK_LIBRARY_PATH:+:$DYLD_FALLBACK_LIBRARY_PATH}"
export GIO_MODULE_DIR="$root/lib/gio/modules"
export SSL_CERT_FILE="${SSL_CERT_FILE:-$root/cacert.pem}"
export GST_PLUGIN_SYSTEM_PATH_1_0="$root/lib/gstreamer-1.0"
export GST_PLUGIN_PATH_1_0=""
export GST_PLUGIN_SCANNER_1_0="$root/gst-plugin-scanner"
exec "$root/rsmil-bin" "$@"
''')
launcher.chmod(0o755)
with (app / "Info.plist").open("wb") as info:
    plistlib.dump({
        "CFBundleIdentifier": "org.rsmil.player",
        "CFBundleName": "RSMIL Player",
        "CFBundlePackageType": "APPL",
        "CFBundleExecutable": "rsmil",
        "CFBundleVersion": "1",
        "CFBundleShortVersionString": "0.1.0",
        "NSHighResolutionCapable": True,
    }, info)
cli = distribution / "rsmil"
cli.write_text('''#!/bin/sh
root=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
exec "$root/RSMIL Player.app/Contents/MacOS/rsmil" "$@"
''')
cli.chmod(0o755)
shutil.copytree("examples", distribution / "examples")
for dest in sorted(sources):
    inventory.append({"file": str(dest.relative_to(distribution)),
                      "sha256": hashlib.sha256(dest.read_bytes()).hexdigest()})
(distribution / "native-files.json").write_text(json.dumps(inventory, indent=2) + "\n")
(distribution / "plugins.json").write_text(json.dumps(plugin_metadata, indent=2) + "\n")
print(distribution)
