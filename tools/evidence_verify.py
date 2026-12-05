import argparse
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

ZERO = "0" * 64


def canonical_hash(entry):
    body = {k: v for k, v in entry.items() if k != "hash"}
    text = json.dumps(body, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def prefix_sha(path, length):
    h = hashlib.sha256()
    left = length
    with open(path, "rb") as f:
        while left > 0:
            chunk = f.read(min(left, 1 << 20))
            if not chunk:
                return None
            h.update(chunk)
            left -= len(chunk)
    return h.hexdigest()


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
    if not broken:
        rep.ok("Hash-Kette lueckenlos und unveraendert: %d Eintraege (seq 0 bis %d)" % (len(entries), len(entries) - 1))
    return not broken


def resolve(rel, data_root, config):
    if rel.startswith("config/"):
        return config if config else None
    return data_root / rel


def verify_manifests(entries, evidence, data_root, config, rep):
    anchors = [e for e in entries if e.get("event") == "anchor"]
    last = anchors[-1] if anchors else None
    for e in anchors:
        d = e["details"]
        path = evidence / d["manifest"]
        tag = "Manifest %s (seq %d)" % (d["manifest"], e["seq"])
        if not path.exists():
            rep.fail(tag + ": Datei fehlt")
            continue
        raw = path.read_bytes()
        if hashlib.sha256(raw).hexdigest() != d["manifest_sha256"]:
            rep.fail(tag + ": Pruefsumme weicht von der Kette ab")
            continue
        missing, changed, shorter, checked = [], [], [], 0
        for line in raw.decode("utf-8").splitlines():
            m = re.match(r"^([0-9a-f]{64})  (\d+)  (.+)$", line)
            if not m:
                rep.fail(tag + ": ungueltige Zeile " + repr(line))
                continue
            sha, length, rel = m.group(1), int(m.group(2)), m.group(3)
            target = resolve(rel, data_root, config)
            if target is None:
                continue
            if not Path(target).exists():
                missing.append(rel)
                continue
            got = prefix_sha(target, length)
            if got is None:
                shorter.append(rel)
            elif got != sha:
                changed.append(rel)
            checked += 1
        if e is not last and not (missing or changed or shorter):
            continue
        if missing or changed or shorter:
            msg = tag + ": %d Dateien geprueft" % checked
            if missing:
                msg += "; FEHLEND: " + ", ".join(missing)
            if changed:
                msg += "; VERAENDERT: " + ", ".join(changed)
            if shorter:
                msg += "; VERKUERZT: " + ", ".join(shorter)
            if rel_is_config_only(missing + changed + shorter):
                rep.info(msg + " (nur Konfigurationsdatei, kann legitim geaendert worden sein, siehe config_changed)")
            else:
                rep.fail(msg)
        else:
            rep.ok(tag + ": %d Dateien geprueft, alle Praefixe identisch" % checked)
    if not anchors:
        rep.fail("Kette enthaelt keine Anker-Eintraege")
    else:
        rep.ok("%d Anker-Eintraege mit Manifest geprueft (ausfuehrlich nur der letzte oder fehlerhafte)" % len(anchors))


def rel_is_config_only(rels):
    return bool(rels) and all(r.startswith("config/") for r in rels)


def verify_stamps(entries, evidence, cas, rep):
    by_seq = {e["seq"]: e for e in entries}
    tsrs = sorted(evidence.glob("head-*.*.tsr"))
    if not tsrs:
        rep.fail("keine Zeitstempel-Antworten (.tsr) gefunden")
        return
    stamped = set()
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
        cmd = ["openssl", "ts", "-verify", "-digest", entry["hash"], "-in", str(tsr)]
        for opt, files in cas:
            for f in files:
                cmd += [opt, f]
        res = subprocess.run(cmd, capture_output=True, text=True)
        gen = subprocess.run(["openssl", "ts", "-reply", "-in", str(tsr), "-text"], capture_output=True, text=True)
        stamp_time = "unbekannt"
        for line in gen.stdout.splitlines():
            if line.strip().startswith("Time stamp:"):
                stamp_time = line.split(":", 1)[1].strip()
        if res.returncode == 0:
            stamped.add(seq)
            rep.ok("%s (%s): Zeitstempel gueltig, genTime = %s, bestaetigt Kettenhash seq %d" % (tsr.name, label, stamp_time, seq))
        else:
            rep.fail("%s (%s): Verifikation fehlgeschlagen: %s" % (tsr.name, label, (res.stderr or res.stdout).strip().splitlines()[-1] if (res.stderr or res.stdout).strip() else "unbekannt"))
    if stamped:
        newest = max(stamped)
        rep.info("juengster verifizierter Zeitstempel bezieht sich auf seq %d von %d; Eintraege danach sind nur durch die Kette, noch nicht extern, abgesichert" % (newest, len(entries) - 1))
    else:
        rep.fail("kein einziger Zeitstempel konnte verifiziert werden")


def main(argv):
    p = argparse.ArgumentParser(description="Prueft Hash-Kette, Manifeste und RFC-3161-Zeitstempel von heatd")
    p.add_argument("evidence_dir")
    p.add_argument("data_root")
    p.add_argument("--config", help="Pfad der Konfigurationsdatei fuer config/-Eintraege der Manifeste")
    p.add_argument("--cafile", action="append", default=[], help="CA-Bundle (openssl -CAfile), mehrfach moeglich")
    p.add_argument("--untrusted", action="append", default=[], help="Zwischenzertifikate (openssl -untrusted), z.B. freetsa tsa.crt")
    p.add_argument("--no-stamps", action="store_true", help="Zeitstempel nicht pruefen")
    a = p.parse_args(argv)
    evidence, data_root = Path(a.evidence_dir), Path(a.data_root)
    rep = Report()
    log = evidence / "log.jsonl"
    if not log.exists():
        print("[FEHLER]  log.jsonl nicht gefunden in " + str(evidence))
        return 2
    entries = load_chain(log, rep)
    chain_ok = verify_chain(entries, rep)
    if chain_ok:
        verify_manifests(entries, evidence, data_root, Path(a.config) if a.config else None, rep)
        if not a.no_stamps:
            verify_stamps(entries, evidence, [("-CAfile", a.cafile), ("-untrusted", a.untrusted)], rep)
    print()
    if rep.failures:
        print("ERGEBNIS: %d Pruefung(en) FEHLGESCHLAGEN. Die Beweiskette ist nicht vollstaendig intakt." % rep.failures)
        return 1
    print("ERGEBNIS: alle Pruefungen bestanden. Kette, Rohdaten-Praefixe%s sind konsistent." % ("" if a.no_stamps else " und Zeitstempel"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
