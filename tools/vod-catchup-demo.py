#!/usr/bin/env python3
"""Run a loopback-only Ciné+ Festival Xtream target without changing an existing instance."""
import argparse
from contextlib import ExitStack
from datetime import datetime, timedelta, timezone
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
from shutil import which
import subprocess
import tempfile
from threading import Thread
import time
from xml.etree import ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
CHANNEL = "cine-plus-festival.test"
DEMO_TMDB_ID = 1356670
FFMPEG = ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error"]


class SlateHandler(SimpleHTTPRequestHandler):
    extensions_map = {
        **SimpleHTTPRequestHandler.extensions_map,
        ".m3u8": "application/vnd.apple.mpegurl",
        ".ts": "video/mp2t",
    }


def start_slate(work, stack):
    live = work / "live"
    live.mkdir()
    origin = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), partial(SlateHandler, directory=live)))
    Thread(target=origin.serve_forever, daemon=True).start()
    stack.callback(origin.shutdown)
    ffmpeg_args = [
        "-re", "-loop", "1", "-framerate", "10", "-i", str(ROOT / "resources/channel_unavailable.jpg"),
        "-vf", "scale=640:-2", "-c:v", "libx264", "-threads", "1", "-pix_fmt", "yuv420p", "-g", "20",
        "-f", "hls", "-hls_time", "2", "-hls_list_size", "4", "-hls_flags", "delete_segments+temp_file", "1.m3u8",
    ]
    slate = stack.enter_context(subprocess.Popen(FFMPEG + ffmpeg_args, cwd=live))
    stack.callback(slate.terminate)
    deadline = time.monotonic() + 20
    while not (live / "1.m3u8").is_file():
        if slate.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError("FFmpeg no ha generado la imagen de directo en HLS")
        time.sleep(0.1)
    return f"http://127.0.0.1:{origin.server_port}/1.m3u8"


def create_test_guide(work, now):
    guide = work / "festival.xml"
    start = now - timedelta(hours=2)
    stop = start + timedelta(minutes=30)
    stamp = "%Y%m%d%H%M%S %z"
    tv = ET.Element("tv")
    channel = ET.SubElement(tv, "channel", id=CHANNEL)
    ET.SubElement(channel, "display-name").text = "Ciné+ Festival (prueba)"
    programme = ET.SubElement(tv, "programme", channel=CHANNEL, start=start.strftime(stamp), stop=stop.strftime(stamp))
    ET.SubElement(programme, "title").text = "Festival test clip"
    ET.SubElement(programme, "episode-num", system="themoviedb.org").text = f"movie/{DEMO_TMDB_ID}"
    ET.ElementTree(tv).write(guide, encoding="utf-8", xml_declaration=True)
    return guide


def create_test_library(work):
    # A test asset, not a copy of the film. The filename parser supplies its TMDB ID.
    library = work / "movies"
    library.mkdir()
    print(f"VOD de prueba: clip de seis segundos con el TMDB de Heldin ({DEMO_TMDB_ID}).", flush=True)
    subprocess.run(FFMPEG + [
        "-f", "lavfi", "-i", "testsrc2=size=480x270:rate=24", "-t", "6", "-threads", "1", "-c:v", "libx264",
        "-movflags", "+faststart", str(library / f"Festival test clip [tmdb-{DEMO_TMDB_ID}].mp4"),
    ], check=True)
    return library


def write_config(config, port, guide, library, live_url, password):
    config.mkdir()
    lineup = config / "festival.m3u"
    lineup.write_text(
        f'#EXTM3U\n#EXTINF:-1 tvg-id="{CHANNEL}" group-title="Festival",Ciné+ Festival (prueba)\n{live_url}\n',
        encoding="utf-8",
    )
    target = {
        "name": "festival", "filter": 'Group ~ ".*"',
        "output": [{"type": "xtream", "skip_live_direct_source": True, "skip_video_direct_source": True}],
        "options": {"epg_output": {"vod_catchup": {CHANNEL: 7}}},
    }
    credentials = {"username": "festival", "password": password, "proxy": "reverse", "server": "default", "status": "Active"}
    files = {
        "config.yml": {
            "api": {"host": "127.0.0.1", "port": port}, "storage_dir": "data", "web_ui": {"enabled": False},
            "library": {
                "enabled": True,
                "metadata": {"read_existing": {"kodi": True, "jellyfin": True, "plex": True},
                             "fallback_to_filename": True, "formats": []},
                "scan_directories": [{"path": str(library.resolve()), "content_type": "movie", "follow_symlinks": False}],
            },
        },
        "source.yml": {
            "inputs": [
                {"name": "festival-live", "type": "m3u", "url": str(lineup), "epg": {"sources": [{"url": guide.resolve().as_uri()}]}},
                {"name": "movies", "type": "library"},
            ],
            "sources": [{"inputs": ["festival-live", "movies"], "targets": [target]}],
        },
        "api-proxy.yml": {
            "server": [{"name": "default", "protocol": "http", "host": "127.0.0.1", "port": str(port),
                        "timezone": "UTC", "message": "Festival"}],
            "user": [{"target": "festival", "credentials": [credentials]}],
        },
    }
    for name, data in files.items():
        (config / name).write_text(json.dumps(data, indent=2), encoding="utf-8")  # JSON is valid YAML.


def run_demo(args, work, stack):
    config = work / "config"
    password = secrets.token_hex(8)
    guide = args.xml or create_test_guide(work, datetime.now(timezone.utc))
    library = args.library or create_test_library(work)
    write_config(config, args.port, guide, library, start_slate(work, stack), password)
    cmd = [str(args.tuliprox.resolve()), "-H", str(work), "-p", str(config)]
    subprocess.run(cmd + ["--scan-library"], cwd=work, check=True)
    subprocess.run(cmd + ["-t", "festival"], cwd=work, check=True)
    print(f"Xtream: http://127.0.0.1:{args.port}  usuario: festival  contraseña: {password}", flush=True)
    print(f"Configuración temporal: {config}  (Ctrl-C para salir)", flush=True)
    subprocess.run(cmd + ["--server"], cwd=work, check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("xml", type=Path, nargs="?", help="XMLTV guide; by default generate one recent test airing")
    parser.add_argument("--library", type=Path, help="movie directory; by default create one 6-second test clip")
    parser.add_argument("--port", type=int, default=18901)
    build_dir = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    parser.add_argument("--tuliprox", type=Path, default=build_dir / "debug/tuliprox")
    args = parser.parse_args()
    if args.xml is not None and not args.xml.is_file():
        parser.error(f"no se encuentra el archivo XMLTV: {args.xml}")
    if not args.tuliprox.is_file() or (args.library is not None and not args.library.is_dir()):
        parser.error("comprueba la ruta del binario compilado y de la biblioteca")
    if not which("ffmpeg"):
        parser.error("necesitas ffmpeg con libx264 en el PATH")
    if not 1 <= args.port <= 65535:
        parser.error("el puerto debe estar entre 1 y 65535")
    try:
        with tempfile.TemporaryDirectory(prefix="cine-festival-") as directory, ExitStack() as stack:
            run_demo(args, Path(directory), stack)
    except KeyboardInterrupt:
        pass
