import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

ZERO = "0" * 64
USAGE = "Aufruf: python evidence_verify.py <evidence-Verzeichnis> <Datenwurzel> [--config DATEI] [--cafile PEM]... [--untrusted PEM]... [--snapshot-root VERZ] [--interval-min N] [--at-gentime] [--no-stamps]"
OPTIONS = {"--config": "config", "--cafile": "cafile", "--untrusted": "untrusted", "--snapshot-root": "snapshot_root", "--interval-min": "interval_min"}
FLAGS = {"--no-stamps": "no_stamps", "--at-gentime": "at_gentime"}
MANIFEST_LINE = re.compile(r"^([0-9a-f]{64})  (\d+)  (.+)$")
LEGACY_LINE = re.compile(r"^([0-9a-f]{64})  (.+)$")
GEN_TIME_FORMAT = "%b %d %H:%M:%S %Y GMT"
MAX_CLOCK_SKEW_S = 300


def parse_args(argv):
    opts = {"cafile": [], "untrusted": [], "config": None, "snapshot_root": None, "interval_min": 60.0, "no_stamps": False, "at_gentime": False}
    positional = []
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in FLAGS:
            opts[FLAGS[a]] = True
        elif a in OPTIONS:
            i += 1
            if i >= len(argv):
                raise ValueError(a + " braucht einen Wert")
            key = OPTIONS[a]
            if isinstance(opts[key], list):
                opts[key].append(argv[i])
            elif key == "interval_min":
                opts[key] = float(argv[i])
            else:
                opts[key] = argv[i]
        elif a.startswith("--"):
            raise ValueError("unbekannte Option " + a)
        else:
            positional.append(a)
        i += 1
    if len(positional) != 2:
        raise ValueError("erwartet werden zwei Verzeichnisse")
    opts["evidence"], opts["data_root"] = Path(positional[0]), Path(positional[1])
    return opts


def canonical_hash(entry):
    body = {k: v for k, v in entry.items() if k != "hash"}
    text = json.dumps(body, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def prefix_digests(path, lengths):
    out = {}
    h = hashlib.sha256()
    done = 0
    with open(path, "rb") as f:
        for length in sorted(set(lengths)):
            left = length - done
            while left > 0:
                chunk = f.read(min(left, 1 << 20))
                if not chunk:
                    break
                h.update(chunk)
                left -= len(chunk)
                done += len(chunk)
            out[length] = h.copy().hexdigest() if left == 0 else None
            if left > 0:
                break
    for length in lengths:
        out.setdefault(length, None)
    return out


def file_sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_time(text):
    return datetime.fromisoformat(text).astimezone(timezone.utc)


class Report:
    def __init__(self):
        self.failures = 0

    def ok(self, text):
        print("[OK]      " + text)

    def fail(self, text):
        self.failures += 1
        print("[FEHLER]  " + text)

    def info(self, text):
        print("[INFO]    " + text)

    def warn(self, text):
        print("[WARNUNG] " + text)


def load_chain(log, rep):
    entries = []
    for number, line in enumerate(log.read_text(encoding="utf-8").splitlines(), 1):
        if line.strip():
            try:
                entries.append(json.loads(line))
            except ValueError:
                rep.fail("Zeile %d in log.jsonl ist kein gueltiges JSON" % number)
    return entries


def verify_chain(entries, rep):
    prev = ZERO
    broken = False
    for i, e in enumerate(entries):
        problems = []
        if e.get("seq") != i:
            problems.append("seq erwartet %d, gefunden %s" % (i, e.get("seq")))
        if e.get("prev") != prev:
            problems.append("prev passt nicht zum Vorgaenger")
        if e.get("hash") != canonical_hash(e):
            problems.append("hash stimmt nicht mit dem Inhalt ueberein")
        if problems:
            rep.fail("Kette bei Eintrag %d (%s) gebrochen: %s" % (i, e.get("event"), "; ".join(problems)))
            broken = True
            break
        prev = e["hash"]
    if not broken and entries:
        rep.ok("Hash-Kette lueckenlos und unveraendert: %d Eintraege (seq 0 bis %d)" % (len(entries), len(entries) - 1))
    if not entries:
        rep.fail("Kette ist leer")
        return False
    return not broken


class ManifestSet:
    def __init__(self, entries, evidence, data_root, snapshot_root, config, rep):
        self.entries, self.evidence, self.rep = entries, evidence, rep
        self.data_root, self.snapshot_root, self.config = data_root, snapshot_root, config
        self.loaded = []
        self.needs = {}

    def target(self, rel, legacy):
        if rel.startswith("config/"):
            return self.config
        return (self.snapshot_root if legacy else self.data_root) / rel

    def load(self):
        for e in self.entries:
            kind = e.get("event")
            if kind not in ("anchor", "snapshot"):
                continue
            d = e["details"]
            legacy = kind == "snapshot"
            tag = "%s %s (seq %d)" % ("Altformat-Manifest" if legacy else "Manifest", d.get("manifest"), e["seq"])
            path = self.evidence / str(d.get("manifest"))
            if not path.exists():
                self.rep.fail(tag + ": Datei fehlt")
                continue
            raw = path.read_bytes()
            if hashlib.sha256(raw).hexdigest() != d.get("manifest_sha256"):
                self.rep.fail(tag + ": Pruefsumme weicht von der Kette ab")
                continue
            rows = []
            for line in raw.decode("utf-8").splitlines():
                m = LEGACY_LINE.match(line) if legacy else MANIFEST_LINE.match(line)
                if not m:
                    self.rep.fail(tag + ": ungueltige Zeile " + repr(line))
                    continue
                rows.append((m.group(1), None, m.group(2)) if legacy else (m.group(1), int(m.group(2)), m.group(3)))
            if not legacy and d.get("files") != len(rows):
                self.rep.fail(tag + ": files=%s in der Kette, Manifest hat %d Zeilen" % (d.get("files"), len(rows)))
            self.loaded.append((e, tag, legacy, rows))
            for sha, length, rel in rows:
                target = self.target(rel, legacy)
                if length is not None and target is not None:
                    self.needs.setdefault(str(target), set()).add(length)

    def digest_table(self):
        table = {}
        for path, lengths in self.needs.items():
            if os.path.isfile(path):
                table[path] = prefix_digests(path, lengths)
        return table

    def check(self):
        table = self.digest_table()
        last = self.loaded[-1][0] if self.loaded else None
        config_seen = set()
        for e, tag, legacy, rows in self.loaded:
            missing, changed, shorter, grown, checked = [], [], [], [], 0
            config_issue = []
            for sha, length, rel in rows:
                target = self.target(rel, legacy)
                if target is None:
                    continue
                target = Path(target)
                if not target.is_file():
                    (config_issue if rel.startswith("config/") else missing).append(rel)
                    continue
                checked += 1
                if legacy:
                    if file_sha(target) == sha:
                        continue
                    if rel.endswith(".arrows"):
                        grown.append(rel)
                    else:
                        (config_issue if "heatd.toml" in rel else changed).append(rel)
                    continue
                got = table.get(str(target), {}).get(length)
                if got is None:
                    (config_issue if rel.startswith("config/") else shorter).append(rel)
                elif got != sha:
                    (config_issue if rel.startswith("config/") else changed).append(rel)
            if config_issue:
                key = (sha_of_config(rows), tuple(config_issue))
                if key not in config_seen:
                    config_seen.add(key)
                    self.rep.info("%s: Konfigurationsdatei weicht von der damaligen Fassung ab (%s); legitim, wenn die Kette ein passendes config_changed enthaelt, siehe Konfigurationspruefung" % (tag, ", ".join(config_issue)))
            if grown:
                self.rep.info("%s: %d Dateien gewachsen oder veraendert (Altformat ohne Laenge), nur Existenz belegt: %s" % (tag, len(grown), ", ".join(grown[:5]) + (" ..." if len(grown) > 5 else "")))
            if missing or changed or shorter:
                msg = tag + ": %d Dateien geprueft" % checked
                if missing:
                    msg += "; FEHLEND: " + ", ".join(missing)
                if changed:
                    msg += "; VERAENDERT: " + ", ".join(changed)
                if shorter:
                    msg += "; VERKUERZT: " + ", ".join(shorter)
                self.rep.fail(msg)
            elif e is last:
                self.rep.ok(tag + ": %d Dateien geprueft, alle Praefixe identisch" % checked)
        if not self.loaded:
            self.rep.fail("Kette enthaelt keine Anker- oder snapshot-Eintraege")
        else:
            self.rep.ok("%d Manifest-Eintraege geprueft (ausfuehrlich nur der letzte oder fehlerhafte)" % len(self.loaded))


def sha_of_config(rows):
    for sha, length, rel in rows:
        if rel.startswith("config/"):
            return sha
    return None


def verify_config_changes(entries, evidence, rep):
    anchors = [e for e in entries if e.get("event") == "anchor"]
    previous, previous_seq, problems = None, -1, 0
    for e in anchors:
        path = evidence / str(e["details"].get("manifest"))
        if not path.exists():
            continue
        sha = None
        for line in path.read_text(encoding="utf-8").splitlines():
            m = MANIFEST_LINE.match(line)
            if m and m.group(3).startswith("config/"):
                sha = m.group(1)
        if sha is None:
            continue
        if previous is not None and sha != previous:
            documented = any(x["seq"] > previous_seq and x["seq"] < e["seq"] and x.get("event") in ("config_changed", "startup") and x["details"].get("config_sha256") == sha for x in entries)
            if not documented:
                problems += 1
                rep.fail("Konfiguration hat sich bei Anker seq %d geaendert (%s...), aber kein config_changed/startup-Eintrag mit dieser Pruefsumme steht davor" % (e["seq"], sha[:12]))
        previous, previous_seq = sha, e["seq"]
    if not problems and previous is not None:
        rep.ok("jede Aenderung der Konfigurationsdatei ist durch config_changed oder startup in der Kette dokumentiert")


def verify_anchor_gaps(entries, interval_min, rep):
    anchors = [e for e in entries if e.get("event") == "anchor"]
    limit = interval_min * 60 * 1.5
    gaps = 0
    for a, b in zip(anchors, anchors[1:]):
        seconds = (parse_time(b["recorded_utc"]) - parse_time(a["recorded_utc"])).total_seconds()
        if seconds > limit:
            gaps += 1
            starts = [x for x in entries if a["seq"] < x["seq"] < b["seq"] and x.get("event") == "startup"]
            rep.warn("Luecke zwischen Anker seq %d und seq %d: %.0f min (erwartet hoechstens %.0f min)%s" % (a["seq"], b["seq"], seconds / 60, limit / 60, "; dazwischen Neustart dokumentiert" if starts else "; kein startup-Eintrag dazwischen"))
    if not gaps and len(anchors) > 1:
        rep.ok("keine Anker-Luecken groesser als das 1,5-fache des Intervalls (%d Anker)" % len(anchors))


def combined_pem(files):
    if not files:
        return None
    handle = tempfile.NamedTemporaryFile("wb", suffix=".pem", delete=False)
    for f in files:
        handle.write(Path(f).read_bytes() + b"\n")
    handle.close()
    return handle.name


def gen_time(tsr):
    out = subprocess.run(["openssl", "ts", "-reply", "-in", str(tsr), "-text"], capture_output=True, text=True).stdout
    for line in out.splitlines():
        if line.strip().startswith("Time stamp:"):
            text = line.split(":", 1)[1].strip()
            try:
                return text, datetime.strptime(text, GEN_TIME_FORMAT).replace(tzinfo=timezone.utc)
            except ValueError:
                return text, None
    return "unbekannt", None


def query_digest(tsq):
    out = subprocess.run(["openssl", "ts", "-query", "-in", str(tsq), "-text"], capture_output=True, text=True).stdout
    hexes = []
    capture = False
    for line in out.splitlines():
        if line.startswith("Hash Algorithm") or line.startswith("Message data"):
            capture = line.startswith("Message data")
            continue
        if capture:
            if line.strip().startswith("Policy") or line.strip().startswith("Nonce") or line.strip().startswith("Certificate"):
                break
            parts = line.split(" - ")
            if len(parts) > 1:
                hexes.append(parts[1][:47].replace("-", " ").replace(" ", ""))
    return "".join(hexes)


def verify_stamps(entries, evidence, opts, rep):
    by_seq = {e["seq"]: e for e in entries}
    tsrs = sorted(evidence.glob("head-*.*.tsr"))
    if not tsrs:
        rep.fail("keine Zeitstempel-Antworten (.tsr) gefunden")
        return
    ca, untrusted = combined_pem(opts["cafile"]), combined_pem(opts["untrusted"])
    stamped = set()
    try:
        for tsr in tsrs:
            m = re.match(r"^head-(\d+)\.(.+)\.tsr$", tsr.name)
            if not m:
                continue
            seq, label = int(m.group(1)), m.group(2)
            entry = by_seq.get(seq)
            if entry is None:
                rep.fail("%s: Kette hat keinen Eintrag seq %d" % (tsr.name, seq))
                continue
            head_file = evidence / ("head-%05d.hash" % seq)
            if head_file.exists() and head_file.read_text().strip() != entry["hash"]:
                rep.fail("%s: head-Datei passt nicht zum Kettenhash" % head_file.name)
                continue
            stamp_text, stamp_time = gen_time(tsr)
            tsq = evidence / ("head-%05d.tsq" % seq)
            cmd = ["openssl", "ts", "-verify", "-in", str(tsr)]
            if tsq.exists():
                if query_digest(tsq) != entry["hash"]:
                    rep.fail("%s: Anfrage %s enthaelt nicht den Kettenhash" % (tsr.name, tsq.name))
                    continue
                cmd += ["-queryfile", str(tsq)]
            else:
                cmd += ["-digest", entry["hash"]]
            if ca:
                cmd += ["-CAfile", ca]
            if untrusted:
                cmd += ["-untrusted", untrusted]
            if opts["at_gentime"] and stamp_time is not None:
                cmd += ["-attime", str(int(stamp_time.timestamp()))]
            res = subprocess.run(cmd, capture_output=True, text=True)
            nonce_checked = tsq.exists()
            if res.returncode != 0 and nonce_checked and "nonce mismatch" in res.stderr + res.stdout:
                cmd[cmd.index("-queryfile"):cmd.index("-queryfile") + 2] = ["-digest", entry["hash"]]
                res = subprocess.run(cmd, capture_output=True, text=True)
                nonce_checked = False
                rep.warn("%s: Nonce stimmt nicht mit %s ueberein (Anfragedatei gehoert zu einer anderen Anfrage); Pruefung nur gegen den Kettenhash" % (tsr.name, tsq.name))
            if res.returncode == 0:
                stamped.add(seq)
                rep.ok("%s (%s): Zeitstempel gueltig, genTime = %s, bestaetigt Kettenhash seq %d%s" % (tsr.name, label, stamp_text, seq, " (Anfrage/Nonce geprueft)" if nonce_checked else ""))
                if stamp_time is not None:
                    skew = abs((stamp_time - parse_time(entry["recorded_utc"])).total_seconds())
                    if skew > MAX_CLOCK_SKEW_S:
                        rep.warn("%s: genTime weicht %.0f s von recorded_utc ab (lokale Uhr falsch gestellt?)" % (tsr.name, skew))
            else:
                text = (res.stderr or res.stdout).strip()
                rep.fail("%s (%s): Verifikation fehlgeschlagen: %s" % (tsr.name, label, text.splitlines()[-1] if text else "unbekannt"))
    finally:
        for f in (ca, untrusted):
            if f:
                os.unlink(f)
    anchors = [e for e in entries if e.get("event") == "anchor"]
    newest = max(stamped) if stamped else None
    for a in anchors:
        if a["seq"] in stamped:
            continue
        if newest is not None and newest > a["seq"]:
            rep.info("Anker seq %d hat keinen eigenen gueltigen Zeitstempel, ist aber durch den spaeteren Zeitstempel seq %d abgedeckt" % (a["seq"], newest))
        else:
            rep.fail("Anker seq %d hat keinen gueltigen Zeitstempel und wird von keinem spaeteren abgedeckt" % a["seq"])
    if stamped:
        rep.info("juengster verifizierter Zeitstempel bezieht sich auf seq %d von %d; Eintraege danach sind nur durch die Kette, noch nicht extern, abgesichert" % (newest, len(entries) - 1))
    else:
        rep.fail("kein einziger Zeitstempel konnte verifiziert werden")


def main(argv):
    try:
        opts = parse_args(argv)
    except ValueError as e:
        print("[FEHLER]  %s\n%s" % (e, USAGE))
        return 2
    evidence, data_root = opts["evidence"], opts["data_root"]
    snapshot_root = Path(opts["snapshot_root"]) if opts["snapshot_root"] else data_root.resolve().parent
    rep = Report()
    log = evidence / "log.jsonl"
    if not log.exists():
        print("[FEHLER]  log.jsonl nicht gefunden in " + str(evidence))
        return 2
    entries = load_chain(log, rep)
    if verify_chain(entries, rep):
        manifests = ManifestSet(entries, evidence, data_root, snapshot_root, Path(opts["config"]) if opts["config"] else None, rep)
        manifests.load()
        manifests.check()
        verify_config_changes(entries, evidence, rep)
        verify_anchor_gaps(entries, opts["interval_min"], rep)
        if not opts["no_stamps"]:
            verify_stamps(entries, evidence, opts, rep)
    print()
    if rep.failures:
        print("ERGEBNIS: %d Pruefung(en) FEHLGESCHLAGEN. Die Beweiskette ist nicht vollstaendig intakt." % rep.failures)
        return 1
    print("ERGEBNIS: alle Pruefungen bestanden. Kette, Rohdaten-Praefixe%s sind konsistent." % ("" if opts["no_stamps"] else " und Zeitstempel"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
