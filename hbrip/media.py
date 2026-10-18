from __future__ import annotations
import pathlib, shutil, subprocess, struct, tempfile, re, hashlib, sys
from . import config
from .criware import classify
from .ledger import Ledger
from .mediacat import category_for_bank, category_for_movie
from .utf import UTF


def find_vgmstream(explicit=None):
    if explicit and pathlib.Path(explicit).exists():
        return str(explicit)
    cands = []
    if getattr(sys, "frozen", False):  # PyInstaller exe: look next to the exe
        exe_dir = pathlib.Path(sys.executable).resolve().parent
        cands += [exe_dir / "vgmstream-cli.exe",
                  exe_dir / "tools" / "vgmstream" / "vgmstream-cli.exe"]
    here = pathlib.Path(__file__).resolve().parent
    cands += [here.parent / "tools" / "vgmstream" / "vgmstream-cli.exe",
              pathlib.Path("tools/vgmstream/vgmstream-cli.exe")]
    for c in cands:
        if c.exists():
            return str(c)
    return shutil.which("vgmstream-cli")


def _find_tool(exe_name, explicit=None, subdir=None):
    """Resolve an external binary: explicit -> CWD -> tools/<subdir>/ -> PATH.

    External tools are NEVER bundled into the exe (per project policy); we only
    locate them. We try the given name and a `.exe` variant.
    """
    names = [exe_name, exe_name + ".exe"] if not exe_name.endswith(".exe") else [exe_name]
    if explicit and pathlib.Path(explicit).exists():
        return str(explicit)
    roots = [pathlib.Path.cwd()]
    if getattr(sys, "frozen", False):
        roots.append(pathlib.Path(sys.executable).resolve().parent)
    here = pathlib.Path(__file__).resolve().parent
    roots.append(here.parent)
    for root in roots:
        for n in names:
            cands = [root / n] + ([root / "tools" / subdir / n] if subdir else [])
            for cand in cands:
                if cand.exists():
                    return str(cand)
    for n in names:
        w = shutil.which(n)
        if w:
            return w
    return None


def find_ffmpeg(explicit=None):
    return _find_tool("ffmpeg", explicit, subdir="ffmpeg")


def find_ffprobe(explicit=None):
    return _find_tool("ffprobe", explicit, subdir="ffmpeg")


def _magic4(path) -> bytes:
    """First 4 bytes (the format magic) of a file, without reading the whole file.

    The Sound dir holds multi-hundred-MB AWB banks and GB-scale USM movies;
    ``read_bytes()[:4]`` would pull each one entirely into RAM just to sniff the
    magic -- and the two-pass scan did it twice per file -- defeating the
    streaming, low-RAM design. Returns ``b""`` on an unreadable file (so
    :func:`classify` yields ``None``, matching the old read-failure handling)."""
    try:
        with open(path, "rb") as fh:
            return fh.read(4)
    except OSError:
        return b""


def subsong_count(vg, awb_path):
    r = subprocess.run([vg, "-m", str(awb_path)], stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True)
    m = re.search(r"stream count:\s*(\d+)", r.stdout, re.I)
    return int(m.group(1)) if m else 1


def extract_one(vg, src_path, out_dir, keycode):
    """Decode every subsong of one AWB bank to out_dir/<NNNN>.wav. Returns the WAV paths."""
    out_dir = pathlib.Path(out_dir); out_dir.mkdir(parents=True, exist_ok=True)
    work = pathlib.Path(tempfile.mkdtemp())
    try:
        awb = work / "bank.awb"
        shutil.copy(src_path, awb)
        (work / "bank.awb.hcakey").write_bytes(struct.pack(">Q", keycode))
        n = subsong_count(vg, awb)
        made = []
        for s in range(1, n + 1):
            wav = out_dir / f"{s:04d}.wav"
            r = subprocess.run([vg, "-s", str(s), "-o", str(wav), str(awb)],
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            if r.returncode == 0 and wav.exists():
                made.append(wav)
        return made
    finally:
        shutil.rmtree(work, ignore_errors=True)


def awb_md5_index(sound_dir):
    """{content_md5_hex: path} for every AFS2 (AWB) file."""
    idx = {}
    for p in sorted(pathlib.Path(sound_dir).rglob("*")):
        if not p.is_file() or _magic4(p) != b"AFS2":
            continue          # sniff the 4-byte magic before the full read+hash
        idx[hashlib.md5(p.read_bytes()).hexdigest()] = p
    return idx


def acb_pair(acb_bytes):
    """Return (name, awb_md5_hex) from an ACB, or None."""
    try:
        t = UTF(acb_bytes)
        blob = t.get_cell(0, "StreamAwbHash")
        if not isinstance(blob, (bytes, bytearray)) or len(blob) < 4:
            return None
        saw = UTF(bytes(blob))
        name = saw.get_cell(0, "Name"); h = saw.get_cell(0, "Hash")
        if not name or not isinstance(h, (bytes, bytearray)) or len(h) != 16:
            return None
        return name, h.hex()
    except Exception:
        return None


def _decode_named(vg, awb_path, acb_path, out_dir, keycode):
    """Stage <stem>.awb + <stem>.acb + .hcakey, decode all subsongs to cue-named WAVs."""
    out_dir = pathlib.Path(out_dir); out_dir.mkdir(parents=True, exist_ok=True)
    work = pathlib.Path(tempfile.mkdtemp())
    try:
        stem = "bank"
        shutil.copy(awb_path, work / f"{stem}.awb")
        if acb_path:
            shutil.copy(acb_path, work / f"{stem}.acb")   # sibling -> cue names
        (work / f"{stem}.awb.hcakey").write_bytes(struct.pack(">Q", keycode))
        subprocess.run([vg, "-S", "0", "-o", str(out_dir / "?n.wav"), str(work / f"{stem}.awb")],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return sorted(str(w) for w in out_dir.glob("*.wav"))
    finally:
        shutil.rmtree(work, ignore_errors=True)


def _video_from_usm(path, out_root, ffmpeg, keycode):
    """Demux one CRID/USM movie to out_root/Movie/<Category>/<name>.mp4; return [output path]."""
    from . import usm
    d = usm.demux_usm(pathlib.Path(path).read_bytes(), keycode=keycode)
    out = movie_out_path(out_root, d["name"])
    usm.remux_to_mp4(d["ivf"], out, ffmpeg)
    return [str(out)]


def bank_out_dir(out_root, name) -> pathlib.Path:
    """Output directory for a Sound bank: Sound/<Category>/<name>."""
    return pathlib.Path(out_root) / "Sound" / category_for_bank(name) / name


def movie_out_path(out_root, name) -> pathlib.Path:
    """Output path for a movie: Movie/<Category>/<name>.mp4."""
    return pathlib.Path(out_root) / "Movie" / category_for_movie(name) / (name + ".mp4")


# Decoded-audio output formats. Source is CRIWARE HCA (already lossy); Opus is
# the transparent, ~90%-smaller default. 'wav' keeps the raw vgmstream PCM.
EXT = {"opus": ".opus", "vorbis": ".ogg", "flac": ".flac", "wav": ".wav"}
_CODEC = {
    "opus": ["-c:a", "libopus", "-b:a", "96k", "-vbr", "on"],
    "vorbis": ["-c:a", "libvorbis", "-q:a", "5"],
    "flac": ["-c:a", "flac"],
}


def _encode(wav_path, dst_path, fmt, ffmpeg) -> str:
    """Encode one decoded WAV to ``fmt`` at ``dst_path`` (removing the WAV).
    ``fmt='wav'`` just moves it. Returns the final path."""
    wav = pathlib.Path(wav_path)
    dst = pathlib.Path(dst_path)
    dst.parent.mkdir(parents=True, exist_ok=True)
    if fmt == "wav":
        if wav.resolve() != dst.resolve():
            shutil.move(str(wav), str(dst))
        return str(dst)
    if not ffmpeg:
        raise RuntimeError(f"ffmpeg is required to encode {fmt!r} audio")
    r = subprocess.run([ffmpeg, "-y", "-loglevel", "error", "-i", str(wav), "-vn",
                        *_CODEC[fmt], str(dst)],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if r.returncode != 0 or not dst.exists():
        raise RuntimeError(f"ffmpeg failed encoding {wav.name} -> {fmt}")
    wav.unlink(missing_ok=True)
    return str(dst)


def _encode_dir(out_dir, fmt, ffmpeg) -> list[str]:
    """Encode every ``*.wav`` in ``out_dir`` to ``fmt`` (in place). ``wav`` is a
    no-op. Returns the final file paths."""
    out_dir = pathlib.Path(out_dir)
    wavs = sorted(out_dir.glob("*.wav"))
    if fmt == "wav":
        return [str(w) for w in wavs]
    return [_encode(str(w), str(w.with_suffix(EXT[fmt])), fmt, ffmpeg) for w in wavs]


def _media_worker(args):
    """Picklable pool worker: decode+encode ONE bank or demux ONE movie. Never
    touches the ledger (the parent is the sole writer), so concurrent decoding
    never hits 'database is locked'. Returns ``(src, status, payload, kind)``."""
    kind, src, awb, name, out_root, keycode, audio_format, vg, ff, vkey, video = args
    try:
        out_root = pathlib.Path(out_root)
        if kind == "acb":
            bank_dir = bank_out_dir(out_root, name)
            _decode_named(vg, awb, src, bank_dir, keycode)
            return (src, "done", len(_encode_dir(bank_dir, audio_format, ff)), kind)
        if kind == "awb":
            bank_dir = bank_out_dir(out_root, name)
            extract_one(vg, src, bank_dir, keycode)
            return (src, "done", len(_encode_dir(bank_dir, audio_format, ff)), kind)
        if kind == "usm":
            made = _video_from_usm(src, out_root, ff, vkey) if (video and ff) else []
            return (src, "done", len(made), kind)
        return (src, "done", 0, kind)
    except Exception as e:
        return (src, "failed", str(e), kind)


def extract_media(sound_dir, out_root, ledger_path, keycode=None, vgmstream=None,
                  ffmpeg=None, video=True, audio=True, audio_format="opus", workers=None,
                  budget=None, progress=None):
    """Decode the Sound dir into out_root/{Sound,Movie}/<Category>/..., one
    scheduler task per bank/movie (CPU/RAM-scaled). The parent does the ACB->AWB
    pairing scan and is the sole ledger writer; workers only decode/encode."""
    if audio_format not in EXT:
        raise ValueError(f"unknown audio_format {audio_format!r} (choose from {sorted(EXT)})")
    keycode = config.HCA_KEYCODE if keycode is None else keycode
    vg = find_vgmstream(vgmstream)
    # audio=False is a movies-only run: vgmstream decodes audio banks, so its
    # absence must not sink a run that never touches one.
    if audio and not vg:
        raise RuntimeError("vgmstream-cli not found (pass vgmstream= or place it in tools/vgmstream/)")
    ff = find_ffmpeg(ffmpeg)
    if audio and audio_format != "wav" and not ff:
        raise RuntimeError(f"ffmpeg is required for --audio-format {audio_format}")
    from . import usm, scheduler
    vkey = config.HCA_KEYCODE if usm.MASKED else None
    sound_dir = pathlib.Path(sound_dir); out_root = pathlib.Path(out_root)
    led = Ledger(ledger_path)
    try:
        files = sorted(p for p in sound_dir.rglob("*") if p.is_file())
        kinds = {}
        for f in files:
            try:
                kinds[f] = classify(_magic4(f))
            except Exception:
                kinds[f] = None
        idx = awb_md5_index(sound_dir)         # {md5: awb_path}

        # --- pair every ACB to its AWB up front (done or not), so the orphan
        #     determination below is complete regardless of resume state ---
        paired_awbs = set()
        acb_info = {}
        for f in files:
            if kinds.get(f) != "ACB":
                continue
            pair = acb_pair(f.read_bytes())
            awb = idx.get(pair[1]) if pair else None
            acb_info[f] = (pair, awb)
            if awb is not None:
                paired_awbs.add(awb)

        # --- dispose each file: a worker task (real decode/demux), an immediate
        #     no-op completion, or a resume skip ---
        def _task(kind, f, awb, name):
            return (kind, str(f), (str(awb) if awb else None), name, str(out_root),
                    keycode, audio_format, vg, ff, vkey, video)

        tasks, done_now, nskip = [], [], 0
        for f in files:
            if led.is_done(f):
                nskip += 1
                continue
            kind = kinds.get(f)
            if not audio and kind != "USM":
                done_now.append(str(f))   # movies-only: banks are out of scope
            elif kind == "ACB":
                pair, awb = acb_info.get(f, (None, None))
                if awb is not None:
                    tasks.append(_task("acb", f, awb, pair[0]))
                else:
                    done_now.append(str(f))   # ACB with no external pairing
            elif kind == "AWB" and f not in paired_awbs:
                tasks.append(_task("awb", f, None, f.name))
            elif kind == "USM" and video and ff:
                tasks.append(_task("usm", f, None, None))
            else:
                done_now.append(str(f))       # paired AWB, USM w/o ffmpeg, or unknown

        if progress and nskip:
            progress(nskip)
        for src in done_now:
            led.record(src, "done", 0)
            if progress:
                progress(1)

        banks = [0]

        def _record(r):
            src, status, payload, kind = r
            if status == "done":
                led.record(src, "done", payload)
                if kind in ("acb", "awb") and payload > 0:
                    banks[0] += 1
            else:
                led.mark_failed(src, payload)
            if progress:
                progress(1)

        scheduler.run(tasks, _media_worker, workers=workers, budget=budget, on_result=_record)
        return banks[0]
    finally:
        led.close()


# Backward-compatible alias: the module was renamed audio.py -> media.py.
extract_audio = extract_media
