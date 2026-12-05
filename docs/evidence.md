# Verfahrensdokumentation: manipulationssichere Messdaten (heatd Evidence)

Stand dieser Dokumentation: Implementierung in `crates/heatd/src/evidence.rs`, Pruefwerkzeug `tools/evidence_verify.py`. Diese Dokumentation enthaelt bewusst keine personenbezogenen Angaben.

## 1. Zweck

heatd zeichnet Messwerte und Ereignisse einer Heizungssteuerung auf (Temperaturen, Sollwerte, Ventilstellungen, Fensterzustaende, Geraetemeldungen). Das Verfahren soll es einem Dritten (z. B. einem Sachverstaendigen) ermoeglichen, ohne Vertrauen in den Betreiber zu pruefen:

1. dass eine Aufzeichnung zu einem bestimmten Zeitpunkt T bereits in genau dieser Form existierte (Existenznachweis),
2. dass sie seither nicht veraendert wurde (Integritaetsnachweis),
3. dass Luecken oder nachtraegliche Eingriffe sichtbar werden.

## 2. Was erfasst wird

- **Rohdaten-Lake**: Alle Messungen und Ereignisse werden als Arrow-IPC-Streams unter `<data>/raw/<Strom>/<Datum>[.N].arrows` geschrieben. Die Dateien sind append-only: Es werden nur Datenbloecke angehaengt und nach jedem Block mit `fsync` gesichert. Abgeschlossene Tage werden zusaetzlich nach Parquet verdichtet; die Rohdateien bleiben unveraendert bestehen.
- **Konfigurationsdatei** des Dienstes (Raumzuordnung, Schwellwerte), damit nachvollziehbar ist, mit welchen Einstellungen gemessen wurde.
- **Ereignisse in der Beweiskette**: Dienststart (Version, Quellcode-Stand, Konfigurationspruefsumme, Zuordnung Raum zu Geraeteknoten), Konfigurationsaenderung, Ausloesen und Aufheben von Geraetemeldungen (Alarmen), sowie alle manuell eingetragenen Ereignisse.

## 3. Ablauf

Beim Start und danach stuendlich (`[evidence] interval_min`) erstellt der Dienst einen **Anker**:

1. **Manifest**: Fuer jede Datei unter `<data>/raw/` und fuer die Konfigurationsdatei wird die aktuelle Laenge L in Bytes festgestellt und die SHA-256-Pruefsumme der **ersten L Bytes** berechnet. Da Rohdateien nur wachsen, bleibt diese Praefix-Pruefsumme auch bei spaeterem Anwachsen der Datei gueltig. Dateien, deren Laenge und Aenderungszeit sich nicht geaendert haben, werden nicht neu gelesen. Das Manifest wird als `manifest-<yyyymmddThhmmssZ>.sha256` gespeichert, eine Zeile je Datei: `<sha256>  <L>  <relativer Pfad>` (zwei Leerzeichen als Trenner). Die Konfigurationsdatei erscheint als `config/<Dateiname>`.
2. **Kettenglied**: Ein Eintrag `anchor` mit der Pruefsumme des Manifests wird an die Hash-Kette angehaengt.
3. **Externer Zeitstempel**: Der Hash des neuen Kettenkopfs wird bei den konfigurierten Zeitstempeldiensten (TSA) nach RFC 3161 gestempelt. Gespeichert werden `head-NNNNN.hash` (Kettenhash, hex), `head-NNNNN.tsq` (die Anfrage) und `head-NNNNN.<TSA-Name>.tsr` (die signierte Antwort). Die Nummer entspricht der Eintragsnummer `seq`.

Der Zeitstempelvorgang laeuft im Hintergrund. Ein Ausfall eines Dienstes wird protokolliert und beim naechsten Intervall mit dem dann neuen Kettenkopf nachgeholt; die Steuerung der Heizung wird nie blockiert. Der aktuelle Stand ist ueber `/api/state` unter `evidence` einsehbar (`last_anchor_utc`, `last_seq`, `tsa_ok`, `last_error`). Der Zeitpunkt `recorded_utc` wird erst genommen, nachdem das Manifest berechnet wurde. Manifestdateien werden nie ueberschrieben (bei gleicher Sekunde erhaelt der Name ein Suffix). `files` im Anker-Eintrag entspricht der Zeilenzahl des Manifests; die Pruefung vergleicht beides.

Schreibzugriffe auf `log.jsonl` (heatd und das manuelle Werkzeug `evlog.py`) sind ueber eine Dateisperre auf `log.lock` im selben Verzeichnis serialisiert (`File::lock` in heatd, `fcntl.flock` in `evlog.py`). Bleibt nach einem Absturz eine unvollstaendige letzte Zeile zurueck, verschiebt heatd diese unveraendert nach `log.jsonl.torn-<sha256-Anfang>`, kuerzt die Kette auf den letzten vollstaendigen Eintrag und schreibt einen Eintrag `chain_recovered` (Pruefsumme und Laenge des Fragments).

## 4. Format der Hash-Kette

Datei `<evidence>/log.jsonl`, eine JSON-Zeile je Eintrag:

| Feld | Inhalt |
|---|---|
| `seq` | fortlaufende Nummer ab 0 |
| `recorded_utc` | UTC, Sekunden, Format `YYYY-MM-DDTHH:MM:SS+00:00` |
| `event` | Ereignisart (`startup`, `config_changed`, `anchor`, `alert_raised`, `alert_cleared`, `alert_unknown_after_restart`, `chain_recovered`, manuelle Ereignisse, `snapshot` im Altformat) |
| `details` | Objekt mit Einzelheiten, ohne Gleitkommazahlen (nur Zeichenketten, ganze Zahlen, Wahrheitswerte, Objekte, Listen) |
| `prev` | `hash` des vorigen Eintrags; bei `seq` 0 64 Nullen |
| `hash` | SHA-256 (hex, Kleinbuchstaben) der kanonischen Darstellung aller Felder ausser `hash` |

**Kanonische Darstellung** (identisch zu Python `json.dumps(obj, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode("utf-8")`):

- Objektschluessel in jeder Ebene aufsteigend nach Unicode-Codepoint sortiert,
- keine Leerzeichen zwischen Elementen (`,` und `:` als Trenner),
- Zeichenketten als UTF-8, Nicht-ASCII-Zeichen (z. B. Umlaute) unmaskiert; maskiert werden nur `"` als `\"`, `\` als `\\`, Zeilenumbruch, Wagenruecklauf, Tabulator, Rueckschritt und Seitenvorschub als `\n \r \t \b \f` sowie uebrige Steuerzeichen unter U+0020 als `\u00xx` (Kleinbuchstaben),
- ganze Zahlen ohne Vorzeichen-Plus und ohne Exponent.

Wird ein Eintrag nachtraeglich veraendert, geloescht oder eingefuegt, stimmt entweder sein eigener `hash` oder der `prev`-Verweis des Nachfolgers nicht mehr.

## 5. Zeitstempeldienste und Uhrzeit

Verwendet werden RFC-3161-Dienste (Standard: `freetsa.org` und `timestamp.digicert.com`, konfigurierbar in `[evidence] tsa`). Die Anfrage enthaelt nur den SHA-256-Hash des Kettenkopfs (Nachrichtenabdruck mit Algorithmus-OID 2.16.840.1.101.3.4.2.1), eine zufaellige Nonce und die Aufforderung, das Zertifikat mitzuliefern. Es verlassen keine Messdaten das Haus. Die Antwort enthaelt die signierte Zeit (`genTime`) des Dienstes.

Die lokale Uhr (`recorded_utc`) wird per NTP synchronisiert; heatd protokolliert Abweichungen im Datenlake (Ereignis `ntp_drift`). Beweiskraeftig fuer die Zeit ist jedoch nicht die lokale Uhr, sondern `genTime` des externen Dienstes.

## 6. Was das Verfahren belegt

- **Existenz und Integritaet seit T**: Ein gueltiger Zeitstempel auf Kettenkopf `seq = n` belegt, dass alle Eintraege `0..n` und damit (ueber die Manifest-Pruefsummen) die Rohdaten-Praefixe zum Zeitpunkt `genTime` in genau dieser Form vorlagen.
- **Luecken sind sichtbar**: Anker-Abstaende groesser als das 1,5-fache des Intervalls werden als Warnung gemeldet (mit Hinweis, ob dazwischen ein `startup` dokumentiert ist), Anker ohne gueltigen und ohne spaeter abdeckenden Zeitstempel als Fehler, Spruenge oder Doppelungen der `seq`-Nummern als Kettenbruch. Nach einem Neustart wird ein `startup`-Eintrag geschrieben.
- **Aenderung der Einstellungen** wird als `config_changed` festgehalten; die Pruefung verlangt fuer jede geaenderte Konfigurationspruefsumme einen passenden `config_changed`- oder `startup`-Eintrag vor dem betreffenden Anker, sonst Fehler.
- **Alarme**: `alert_raised` und `alert_cleared` werden nur aus dem laufenden Zustand abgeleitet. Nach einem Neustart werden Alarme erst nach einer Beruhigungszeit (laengerer Wert aus `unreachable_min` und `verify_min`, plus eine Minute) als aufgehoben eingetragen; ein Alarm, der in diesem Prozess nie gesehen wurde, wird als `alert_unknown_after_restart` statt als `alert_cleared` eingetragen, weil ein Neustart den Zustand nicht belegt.

## 7. Grenzen

- Die Zeitstempel sind **keine qualifizierten elektronischen Zeitstempel nach eIDAS**, solange kein qualifizierter Vertrauensdiensteanbieter konfiguriert ist. Sie sind ein technischer Nachweis, kein gesetzlich vermuteter.
- Daten **nach** dem letzten Zeitstempel sind nur durch die Kette, nicht extern gesichert. Die Kette allein schuetzt nicht vor einer vollstaendigen Neuerstellung durch jemanden mit Schreibzugriff; dagegen helfen die externen Zeitstempel und Kopien an anderer Stelle.
- **Loeschen ist moeglich**, wird aber erkennbar: Fehlende Dateien meldet die Pruefung gegen die Manifeste, ein gekuerztes Kettenende widerspricht den extern gestempelten Kopfhashes.
- Nur der Praefix bis zur Laenge L zum Ankerzeitpunkt ist gesichert. Beschaedigt ein Absturz einen unvollstaendigen letzten Datenblock, wird dieser beim Neustart abgeschnitten; die Pruefung meldet die Datei dann als verkuerzt und der Vorgang ist durch den `startup`-Eintrag nachvollziehbar.
- Die Echtheit der Messung selbst (Sensor korrekt?) wird nicht bewiesen, nur dass die Aufzeichnung unveraendert ist.

## 8. Pruefung Schritt fuer Schritt

Benoetigt: Python 3.10 oder neuer und die OpenSSL-Kommandozeile. Kopieren Sie das Beweisverzeichnis (`evidence/`), die Rohdaten (`raw/`) und die Konfigurationsdatei auf den Pruefrechner.

```
python tools/evidence_verify.py <evidence-Verzeichnis> <Datenverzeichnis> --config <heatd.toml> \
  --cafile <freetsa-cacert.pem> --cafile <CA-Bundle> --untrusted <tsa.crt> --at-gentime
```

`<Datenverzeichnis>` ist das Verzeichnis, das `raw/` enthaelt. Weitere Optionen: `--snapshot-root` (Wurzel fuer die Pfade von Altformat-Manifesten, Standard: das uebergeordnete Verzeichnis des Datenverzeichnisses), `--interval-min` (erwartetes Ankerintervall, Standard 60), `--no-stamps`.

- **freetsa.org**: `https://freetsa.org/files/cacert.pem` als `--cafile`, `https://freetsa.org/files/tsa.crt` als `--untrusted`.
- **DigiCert**: das Zertifikatsbuendel des Betriebssystems (z. B. `/etc/ssl/certs/ca-certificates.crt`) als `--cafile`.
- `--cafile` und `--untrusted` duerfen mehrfach angegeben werden. Das Skript fasst alle `--cafile`-Dateien zu einer temporaeren Datei zusammen und uebergibt sie OpenSSL als ein einziges `-CAfile` (OpenSSL wertet sonst nur die letzte Angabe aus); ebenso fuer `--untrusted`. Zertifikate muessen aus einer vom Pruefer selbst gewaehlten, unabhaengigen Quelle stammen.
- `--at-gentime` prueft jeden Zeitstempel zu dessen eigener `genTime` (`openssl ts -verify -attime`). Ohne diese Option wird gegen die aktuelle Zeit geprueft, und die Pruefung scheitert, sobald ein Zertifikat des Zeitstempeldienstes abgelaufen ist, obwohl der Stempel zum Stempelzeitpunkt gueltig war. Fuer langfristige Beweisfuehrung ist `--at-gentime` zu verwenden; die Zertifikatskette muss dann zum Stempelzeitpunkt gueltig gewesen sein.

Das Skript prueft:

1. die Hash-Kette (Nummerierung, `prev`, `hash` je Eintrag),
2. fuer jedes in einem `anchor`-Eintrag genannte Manifest die Manifest-Pruefsumme, die Zeilenzahl gegen `files` und fuer jede aufgefuehrte Datei, ob die ersten L Bytes noch dieselbe Pruefsumme haben (fehlende, veraenderte und verkuerzte Dateien werden einzeln gemeldet). Jede Datei wird dabei nur einmal gelesen, auch wenn sie in vielen Manifesten vorkommt,
3. die Konfigurationsdatei: Weicht sie von einem frueheren Manifest ab, gibt es eine Information je Manifest; jede Aenderung der Pruefsumme zwischen aufeinanderfolgenden Ankern muss durch `config_changed` oder `startup` in der Kette belegt sein, sonst Fehler,
4. Anker-Abstaende (Warnung ab dem 1,5-fachen des Intervalls) und dass jeder Anker einen gueltigen eigenen oder spaeteren Zeitstempel hat,
5. jede `.tsr`-Datei mit `openssl ts -verify` gegen die Anfragedatei `head-NNNNN.tsq` (dadurch wird auch die Nonce geprueft; die Anfragedatei muss den Kettenhash enthalten), ersatzweise gegen `-digest <Kettenhash>`, und gibt `genTime` aus. Weicht `genTime` um mehr als 5 Minuten von `recorded_utc` ab, wird gewarnt (falsch gestellte lokale Uhr).

**Altformat `snapshot`**: Vor der automatischen Verankerung wurde die Kette von Hand mit Eintraegen vom Typ `snapshot` begonnen. Deren Manifest hat zwei Felder je Zeile (`<sha256>  <Pfad>`), die Pfade gelten relativ zur Wurzel des Quellbaums (z. B. `data/raw/...`) und die Pruefsumme umfasst die gesamte Datei zum damaligen Zeitpunkt; eine Laenge wurde nicht festgehalten. Das Skript prueft solche Eintraege gegen `--snapshot-root`. Fehlende Dateien sind ein Fehler. Eine Rohdatei (`.arrows`) mit anderer Pruefsumme wird als "gewachsen oder veraendert, nur Existenz belegt" gemeldet, weil ohne gespeicherte Laenge nicht zwischen Anwachsen und Veraenderung unterschieden werden kann; die Existenz der Datei zum Zeitpunkt des Zeitstempels ist belegt, der damalige Inhalt nur, solange die Datei unveraendert ist. Fuer neue Anker gilt diese Einschraenkung nicht.

Die Ausgabe ist eine deutsche Zusammenfassung. Der Rueckgabewert ist 0 nur bei vollstaendigem Erfolg, sonst ungleich 0 (Warnungen und Informationen aendern ihn nicht).

## 9. Empfehlungen

- Zusaetzlich einen **qualifizierten eIDAS-Zeitstempeldienst** in `[evidence] tsa` eintragen (URL des gewaehlten Vertrauensdiensteanbieters; Dienste mit Zugangsdaten werden derzeit nicht unterstuetzt, Benutzerinformationen in der URL werden aus Dateinamen und Protokollen entfernt, aber nicht zur Anmeldung verwendet), damit die gesetzliche Vermutung der Richtigkeit von Datum und Uhrzeit greift.
- Das Beweisverzeichnis und die Rohdaten regelmaessig an einen **anderen Ort** kopieren (Offsite-Kopie, schreibgeschuetztes Medium) und die Kopie ebenfalls mit dem Skript pruefen.
- Anzeigen von Geraeten (Fotos) und Schriftverkehr datiert aufbewahren und die Dateien mit ihren SHA-256-Werten als Ereignis in die Kette eintragen.
