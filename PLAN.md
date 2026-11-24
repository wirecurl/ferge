# ferge – Plan

Name „ferge“ (norwegisch für Fähre, im Deutschen dichterisch für Fährmann). Ein schneller, moderner File-Transfer-Client für Linux und macOS, der sich am Bedienkonzept von Transmit 5 orientiert. Eigenes Produkt mit eigenem Namen und Look, kein 1:1-Nachbau.

Hauptplattform: Arch Linux mit dem Wayland-Compositor **niri**. macOS ist Zweitplattform.

## Leitprinzip

Es muss absolut performant laufen und sich durchgehend smooth bedienen lassen. Jede Architekturentscheidung wird daran gemessen.

## Technologie

| Bereich | Wahl | Begründung |
|---|---|---|
| Sprache | Rust | kein GC, volle Kontrolle über Streaming, Speicher und Protokollschicht |
| UI | GPUI (Zed-Framework) | GPU-gerendert, Wayland-nativ, keine Webview; unter macOS über Metal |
| Widgets | `gpui-component` | Tabellen, Inputs, Docks, Kontextmenüs, Theme |
| Async | `tokio` | Netzwerk und Dateisystem, getrennt vom UI-Thread |
| SFTP | `russh` + `russh-sftp` | reines Rust, Pipelining möglich |
| SSH-Config | `russh-config` | `~/.ssh/config`, Host-Aliase, ProxyCommand |
| FTP/FTPS | `suppaftp` | Phase 4 |
| S3 | `opendal` | Phase 4 |
| WebDAV | eigener Client über `reqwest` und `quick-xml` | Phase 4; `opendal` hält Uploads ganz im Speicher und ersetzt beim Umbenennen |
| Persistenz | SQLite (`rusqlite`) | Server, Ordner, History, persistente Queue |
| Secrets | `keyring` | Secret Service (Linux) / Keychain (macOS), Fallback siehe unten |

Verworfen: Tauri (WebKitGTK unter Linux zu langsam, Wayland-Probleme), GTK4/libadwaita (auf macOS ein Fremdkörper), Qt/QML (C++-Brücke), Iced (zu wenig fertige Widgets für dichte Dateiansichten), Go (nur rclone spricht dafür, UI-Optionen schwach).

### Versionsstand (geprüft am 2026-11-20)

- `gpui-component = "0.10.0"` pinnt `gpui = { package = "gpui-pre", version = "=0.3.12" }` und `gpui_macros = { package = "gpui-pre-macros", version = "=0.3.12" }`. Die App muss exakt diese GPUI-Version verwenden, nicht `gpui 0.2.x` von crates.io.
- `russh = "0.65.2"`, `russh-sftp = "3.0.1"`, `russh-config = "0.58.0"`, `tokio = "1.54"`.
- Alle Versionen fest pinnen. GPUI ist vor 1.0, Updates werden bewusst eingeplant, nicht nebenbei gezogen.

Toolchain lokal: Rust 1.99.1, Docker vorhanden, Wayland-Session unter niri.

## Architektur

```
crates/
  ferge-core/   kein UI-Code
    remote/       Trait `Remote`: list (Stream), stat, read, write, rename, delete, mkdir, chmod
                  Backends: local, sftp; später ftp/ftps, s3, webdav
    transfer/     Queue, Connection-Pool pro Host, Parallelität, Pause/Resume, Konfliktregeln
    sync/         Diff-Engine (Größe + mtime, optional Checksum), Dry-Run, Ignore-Regeln
    store/        SQLite: Server, Ordner, History, Queue
    secrets/      keyring mit Fallback
  ferge-app/    GPUI-Oberfläche
  ferge-bench/  Benchmark-Harness gegen Test-Server
```

Der Core kennt keine UI. Er streamt Events (Listing-Chunks, Fortschritt, Auth-Rückfragen wie Host-Key-Bestätigung oder Passphrase). Die UI bleibt dadurch austauschbar, und der Core ist ohne Fenster testbar.

### Performance-Regeln

- **Kein I/O auf dem UI-Thread.** Alles Netzwerk- und Dateisystem-I/O läuft auf tokio, die UI bekommt nur Ergebnisse.
- **Streaming-Listings.** Verzeichnisinhalte kommen in Chunks, die Liste füllt sich, während der Server noch antwortet.
- **Listing-Cache pro Verbindung.** Bekannte Pfade erscheinen sofort aus dem Cache und werden im Hintergrund revalidiert.
- **Optimistische UI.** Umbenennen, Löschen und Verschieben erscheinen sofort, bei Fehler Rollback mit Hinweis.
- **SFTP-Pipelining.** Mehrere Read/Write-Requests parallel pro Datei, das ist der größte Durchsatz-Hebel.
- **Connection-Pool pro Host.** Transfers laufen über eigene Kanäle, die Browser-Verbindung bleibt frei.
- **Virtualisierte Listen.** Nur sichtbare Zeilen werden gerendert (`uniform_list`), Sortieren und Filtern arbeiten auf Indizes, nicht auf kopierten Daten.

### Performance-Budgets

Ab Phase 1 automatisiert gemessen:

| Budget | Ziel |
|---|---|
| Kaltstart bis bedienbares Fenster | < 150 ms |
| Tastendruck bis Frame | 1 Frame (8 ms bei 120 Hz) |
| Ordner mit 100.000 Einträgen | Scrollen und Sortieren ohne Frame-Drops |
| Ordnerwechsel auf bekanntem Pfad | sofort aus dem Cache |
| Erste Zeilen eines Remote-Listings | sichtbar, bevor das Listing komplett ist |

## niri und Wayland

- **Beliebige Spaltenbreiten.** Responsives Layout: bei schmaler Spalte ein Pane mit Umschalter statt Dual-Pane, Transfer-Panel klappt ein.
- **Tastatur zuerst.** Alles ohne Maus erreichbar: Command Palette, Type-to-Filter, optional vim-artige Navigation.
- **Dekorationen.** `xdg-decoration` respektieren, keine eigene Titelleiste erzwingen (niri läuft oft mit `prefer-no-csd`).
- **Kein Tray, kein globales Menü.** Transferstatus im Fenster plus Desktop-Notifications.
- **Secrets.** Secret Service erkennen (gnome-keyring, KeePassXC). Fehlt er, Fallback auf eine verschlüsselte lokale Datei mit Master-Passwort.
- **Portale.** Dateidialoge über `xdg-desktop-portal`, Drag & Drop über das Wayland-Protokoll.

## Phasen

### Phase 1 – Fundament (jetzt)

1. Cargo-Workspace mit `ferge-core`, `ferge-app`, `ferge-bench`; Versionen gepinnt.
2. GPUI-Hello-World unter niri bauen und starten: prüfen, dass Wayland, Fractional Scaling und Dekorationen sauber funktionieren.
3. `Remote`-Trait mit Streaming-Listing; Backends `local` und `sftp`.
4. SFTP-Auth: Key, ssh-agent, Passwort, `~/.ssh/config`-Aliase, `known_hosts`-Prüfung mit Rückfrage bei unbekanntem Host-Key.
5. Virtualisierte Dateiliste: Tastaturnavigation, Sortierung (Name, Größe, Datum), Type-to-Filter, Ordner betreten und zurück.
6. Test-Server per Docker: OpenSSH-Container mit einem Ordner aus 100.000 Dateien.
7. Benchmark-Harness für die Budgets oben.

Fertig, wenn: Die App verbindet sich per SFTP mit dem Test-Container, zeigt den 100.000er-Ordner flüssig an, und die Benchmarks halten die Budgets.

### Phase 2 – Server und History

Favoriten mit Ordnern, Quick Connect, zuletzt verbundene Server, Secrets im Keyring, Tabs.

### Phase 3 – Transfers

Queue-Panel, parallele Transfers, Pause/Resume, Konfliktdialog (überschreiben, überspringen, umbenennen, „für alle“), Drag & Drop aus dem Dateimanager.

Direkte Transfers: Daten nehmen den kürzesten Weg statt über diesen Rechner. Der häufigste Fall sind zwei VMs beim selben Hoster, zwischen denen das Netz um ein Vielfaches schneller ist als der Upload zu Hause.

- **Innerhalb eines Servers** kopiert der Server selbst: SFTP-Erweiterung `copy-data` (OpenSSH ab 9.0) in Stücken von 32 MiB auf einem Datenkanal (fortsetzbar, mit Fortschritt), sonst `cp` über einen Exec-Kanal, sonst wie bisher über diesen Rechner. Gilt auch für zwei getrennte Sitzungen desselben Kontos (gleicher Host-Key, Host, Port und Benutzer).
- **Zwischen zwei Servern** schickt die Quelle direkt zum Ziel (Push), oder das Ziel holt bei der Quelle ab (Pull), je nachdem, wer wen erreicht; Push zuerst. Beide Seiten brauchen eine Shell, die aktive zusätzlich `ssh`. Reine SFTP-Zugänge und Root-Sitzungen fallen auf den Weg über diesen Rechner zurück. Hinter einem `ProxyCommand` erreichbare Server nur mit Adressangabe.
- **Rückfrage vorher:** Bevor ferge auf einem Server etwas anlegt, fragt es, ob die beiden Server direkt kopieren dürfen, und sagt, was es dafür ändert. Die Antwort gilt für diesen Transfer, auf Wunsch für dieses Serverpaar bis ferge beendet wird. Nein heißt: über diesen Rechner.
- **Anmeldung** mit einem Ed25519-Schlüssel nur für diesen Auftrag. Der private Teil liegt für die Dauer des Auftrags auf der aktiven Seite (Modus 0600 in einem 0700-Ordner) und wird am Ende gelöscht. Der öffentliche Teil steht auf der passiven Seite mit `restrict`, `expiry-time` und einem festen Befehl in `authorized_keys`. Dieser Befehl kennt nur `probe`, `put`/`get <Nr> <Offset>`, `putb`/`getb <Bündel>` und `cleanup`; Pfade schlägt er in seinen eigenen Tabellen nach. Der Schlüssel kann also nur die Dateien dieses Auftrags schreiben bzw. lesen, nichts sonst. Gegenüber einem weitergeleiteten Agenten hat das den Vorteil, dass der Auftrag ohne ferge weiterlaufen kann. Die aktive Seite vertraut nur dem Host-Key, den ferge für die passive Seite kennt. Eine Verbindung (`ControlMaster`) trägt alle Dateien. Der Schlüssel gilt mindestens 2 h, bei vielen Daten länger (1 MB/s angenommen, höchstens 72 h), in der Ortszeit des Servers (`date +%z`), wie sshd sie liest; solange ferge zusieht, verlängert es ihn. Änderungen an `authorized_keys` laufen unter einer Sperre, damit gleichzeitige Aufträge sich keine Zeilen überschreiben.
- **Kleine Dateien in Bündeln:** Dateien bis 4 MiB, die von vorn beginnen und ihren Namen behalten, gehen ordnerweise in Bündeln (16 bis 512 Dateien, höchstens 64 MiB) als ein `tar`-Strom über eine Sitzung. Die Quelle archiviert mit einem einzigen `tar`-Aufruf, das Ziel entpackt in einen Zwischenordner `<Zielordner>/.ferge-<Auftrag>/<Bündel>`, prüft alle Größen mit einem `wc -c` und legt die Dateien eines Ordners mit einem einzigen `ln` an ihren Platz (ersetzen mit einem `mv -f`). Pro Datei startet so kein eigener Prozess mehr. Symlinks im Strom verwerfen das Bündel, Hardlinks zwischen Dateien werden zu eigenen Kopien, Namen mit Steuerzeichen oder Leerzeichen am Rand gehen einzeln. Ohne `tar` auf beiden Seiten (oder mit `FERGE_DIRECT_BATCH=0`) geht jede Datei einzeln.
- **Ohne diesen Rechner weiterlaufen:** ferge plant vollständig vorab (Listing, alle Konflikte geklärt), legt den Auftrag in `~/.cache/ferge/jobs/<id>` auf beiden Seiten ab und startet den Treiber abgekoppelt (`setsid nohup`). Der Treiber schreibt eine Statuszeile pro Ereignis; ferge liest sie per SFTP mit (25 ms nach jeder Neuigkeit, ohne Neuigkeit seltener bis 250 ms) und schaut alle 5 s, ob der Treiber noch lebt. Verliert ferge die Verbindung oder wird beendet, läuft der Auftrag weiter, entfernt am Ende selbst seinen Schlüssel und den Ordner auf der passiven Seite und wartet 2 min auf ferge; danach räumt er sich bis auf eine kurze Ergebnisdatei selbst ab. Der nächste Auftrag auf diesem Server übernimmt das Ergebnis in seinen Trace und entfernt es. Pause und Abbruch beenden den Treiber über seine Prozessgruppe; Teildateien bleiben, Fortsetzen startet einen neuen Auftrag ab dem letzten Byte. Dateien, die ein gestoppter Auftrag noch fertig bekam, ohne es zu melden, erkennt ferge an Größe und Zeitstempel.
- **Andocken nach einem Neustart:** Vor dem Start schreibt ferge den Auftrag nach `~/.local/state/ferge/jobs/<id>.json`: beide Server so, wie sie verbunden wurden (Host bzw. Alias, Benutzer, Port), jede Datei mit Quelle, Ziel, Größe und Startpunkt, die Bündel und den Zustand beider Server vor dem Auftrag. Beim nächsten Start verbindet sich ferge im Hintergrund mit beiden Servern (Passwörter wie bei jeder Verbindung), liest den Status des Auftrags von vorn, zeigt ihn in der Transferliste, folgt ihm bis zum Ende und räumt auf wie sonst auch, mit der Prüfung „wie vorgefunden“. Ein Auftrag, der inzwischen endete und sich selbst abgeräumt hat, behält dafür seinen Status. Ein so verfolgter Auftrag lässt sich abbrechen, aber nicht pausieren. Sind die Server nicht erreichbar, bleibt der Eintrag für den nächsten Start.
- **Transfers über diesen Rechner** können ohne ferge nicht weiterlaufen. Damit trotzdem nichts verloren geht und nichts liegen bleibt, speichert ferge sie, sobald sie kopieren: den Plan einmal als `~/.local/state/ferge/jobs/t<…>.json`, dazu ein Journal mit jeder Konfliktentscheidung, jeder fertigen Datei und alle 8 MiB den lückenlos bestätigten Stand der laufenden Dateien. Schließen des Fensters während solcher Transfers fragt nach und pausiert sie. Beim nächsten Start stehen gespeicherte Transfers pausiert in der Liste („Paused when ferge quit“), ohne Verbindung; Fortsetzen verbindet beide Seiten (wie ein Tab, mit Passwortfragen) und macht ab dem bestätigten Byte weiter, Abbrechen verbindet und entfernt die Teildateien. Fertige, abgebrochene und aus der Liste entfernte Transfers verschwinden aus dem Speicher.
- **Verbindung verloren** (Zuklappen, Netzwechsel): Ein Transfer schlägt dann nicht fehl, sondern pausiert mit „Connection lost“. ferge verbindet beide Seiten im Hintergrund neu (alle 5 s, bis zu 30 min, solange Netz oder Server fehlen; bei abgelehnter Anmeldung nicht) und macht weiter. Ein direkter Transfer dockt dabei an seinen laufenden Auftrag an, statt einen zweiten zu starten.
- **Server wie vorgefunden:** Vor allem anderen notiert jede Seite den Zustand dessen, was ferge berührt (Login-Ordner, `~/.cache`, `~/.cache/ferge`, `~/.cache/ferge/jobs`, `~/.ssh`, `~/.ssh/authorized_keys`): ob es existiert, was es enthält (Prüfsumme bzw. Einträge) und seine Zeiten. Am Ende entfernt ferge den Auftragsordner, die Ordner, die es dafür angelegt hat, die Schlüsselzeile und was dafür hinzukam (ein fehlender letzter Zeilenumbruch, die Datei, der Ordner `.ssh`), und gibt jedem dieser Pfade seine alten Zeiten zurück, wenn er wieder enthält, was er vorher enthielt. Dann notiert es den Zustand erneut und meldet jeden Unterschied im Trace. Jeder Auftrag räumt außerdem auf, was frühere zurückließen: Schlüssel, deren Auftrag fehlt oder abgelaufen ist, Ordner von Aufträgen, die nicht mehr laufen, eine verwaiste Sperre. `ferge-direct inspect|purge <server>` zeigt bzw. entfernt alle ferge-Spuren auf einem Server.
- **Rückfall:** Scheitert eine Prüfung, läuft der Transfer wie bisher über diesen Rechner. Die Transferliste zeigt den Weg und, solange der Transfer läuft, warum kein direkter Weg ging.
- **Sicherheit:** Pfade gehen nie in eine Kommandozeile. In generierten Skripten stehen sie POSIX-sicher in einfachen Anführungszeichen, für `cp` oktal kodiert über die Standardeingabe. Was ferge außerhalb der Auftragsordner ausführt, geht als Skript über die Standardeingabe von `sh -s`, sodass die Login-Shell (auch fish oder csh) nur diese zwei Wörter sieht. Jede einzeln kopierte Datei landet erst als `<name>.ferge-part`, wird gegen die geplante Größe geprüft und dann ohne Überschreiben umbenannt (`ln`), außer Überschreiben war entschieden; gebündelte genauso aus ihrem Zwischenordner.
- **Umsetzung:** POSIX-Shell-Skripte, die nur voraussetzen, was auf dem Server schon da ist (getestet mit bash und dash lokal und busybox im Container; GNU `tar` bekommt `--no-unquote`, busybox-`ls` taugt wegen ersetzter Zeichen nicht zum Namensvergleich, daher `wc`). Auftragsordner und Statusformat sind so geschnitten, dass später ein kleines ferge-Hilfsprogramm dahinterpassen kann.
- **Tests:** zweiter Container im Testserver, der den ersten erreicht; Integrationstests für Push, Pull (mit Bündeln und Einzeldateien), Rückfall, Ablehnen der Rückfrage, Kopie innerhalb eines Servers, Pause/Fortsetzen und einen Auftrag, der ohne ferge zu Ende läuft und dessen Ergebnis der nächste Auftrag abholt. Jeder prüft, dass beide Server wie vorgefunden bleiben; die Tests laufen dafür nacheinander. Die Skripte selbst laufen in Unit-Tests lokal mit absichtlich bösartigen Dateinamen, darunter Byte-für-Byte- und Zeitstempelvergleiche eines ganzen Login-Ordners vor und nach einem Auftrag. `ferge-bench` vergleicht alle Wege zwischen den Containern.
- **Mitschnitt und Auswertung:** Jeder Transfer schreibt einen Trace (JSON Lines) nach `~/.local/state/ferge/transfers`: Rückfrage, Routenwahl mit allen Proben, jeder Befehl auf den Servern mit Ausgabe und Dauer, jede Datei und jedes Bündel mit Zeiten, Fortschritt pro Sekunde, Phasen, Schlüssel und Verlängerungen, was aufgeräumt wurde, ob jeder Server wie vorgefunden blieb, und am Ende die Logs der Server. `ferge-trace` fasst Traces zusammen. Dazu eine Logdatei `ferge.log` im selben Ordner (`FERGE_LOG`) und Schalter über die Umgebung (`FERGE_ROUTE`, `FERGE_DIRECT_*`, `FERGE_TRACE*`).

Stand und nächste Schritte:

- Gemessen im Loopback zwischen zwei Containern auf einem Rechner (2000 kleine Dateien / 256 MiB): direkt rund 3.600 Dateien/s und 410 MB/s, über diesen Rechner rund 3.400 Dateien/s und 460 MB/s. Über echte Leitungen fällt beim direkten Weg der Upload dieses Rechners weg; eine Messung mit gedrosselter Leitung zu diesem Rechner steht noch aus.
- Weitere Adressen für einen Server (z. B. privates Netz) gibt es bisher nur über `FERGE_DIRECT_ADDRESS`; sie gehören an den Favoriten.
- Die Antwort auf die Rückfrage gilt höchstens bis ferge beendet wird; dauerhaft merken (pro Server in der Library) fehlt noch.
- Endet ein Auftrag ohne ferge so, dass er die Gegenseite nicht mehr erreicht (Netz weg, Neustart), bleibt dort die Schlüsselzeile bis zum Ablauf und bis zum nächsten Auftrag auf diesem Server oder `ferge-direct purge` stehen.

Fertig, wenn: Ein Ordner wandert zwischen den beiden Test-Containern direkt, mit einer Geschwindigkeit nahe `scp` zwischen ihnen, der Transfer läuft weiter, während ferge beendet ist, und nach dem Neustart zeigt ferge den richtigen Stand. Auf dem Ziel bleibt kein Schlüssel zurück.

### Phase 4 – Weitere Protokolle

FTP/FTPS, S3-kompatibel (AWS, R2, B2, MinIO), WebDAV. Integrationstests gegen vsftpd und ProFTPD, MinIO und einen WebDAV-Server in Docker.

Reihenfolge: erst die Grundlagen, die alle drei brauchen, dann FTP/FTPS, S3 und WebDAV, jedes mit Testserver, Integrationstests und Oberfläche, bevor das nächste anfängt.

**Grundlagen**

- **Adressen:** `Destination` bekommt je Protokoll eine Variante, mit Adressen, die `parse` wieder liest:
  - `ftp://[user@]host[:port][/pfad]` (explizites TLS, Port 21) und `ftps://…` (implizites TLS, Port 990);
  - `s3://[access-key@]endpunkt[:port]/[bucket[/pfad]]`, `s3+http://…` nur für lokale Server wie MinIO;
  - `davs://[user@]host[:port][/pfad]` (HTTPS) und `dav://…` (HTTP), wie bei GNOME und KDE.

  Favoriten, Verlauf, Quick Connect und das Adressfeld nehmen alle Formen an. Die bestehende Tabelle `bookmarks` speichert sie schon als Adresse; Zusatzfelder wie Region oder „unverschlüsselt erlaubt“ kommen in eine Migration.
- **Fähigkeiten statt Annahmen:** `Remote::capabilities()` sagt, was ein Backend kann: an einem Offset weiterschreiben, atomar schreiben (das Objekt erscheint erst, wenn es vollständig ist), billig umbenennen, Zeitstempel setzen, Rechte setzen, Symlinks. Die Transfer-Engine richtet sich danach. Wo atomar geschrieben wird (S3), entfällt die `.ferge-part`-Datei: ferge schreibt direkt unter den Zielnamen, ohne Überschreiben mit `If-None-Match: *`, wo der Server es kennt, sonst nach der Prüfung beim Planen. Wo nicht weitergeschrieben werden kann (S3-Upload, WebDAV), beginnt ein fortgesetzter Upload die Datei von vorn; Downloads setzen überall per Range bzw. `REST` fort. Der Inspector bietet Rechte nur an, wo sie gesetzt werden können.
- **Wiederverbinden:** `Remote::destination()` beschreibt, wie man diese Verbindung wieder herstellt. Gespeicherte Transfers und „Connection lost“ nutzen das, ebenso ein gemeinsamer Verbindungsaufbau (`connect::connect`) für Tabs und Transfers, statt SFTP-Endpunkte vorauszusetzen. Direkte Transfers und „als root arbeiten“ bleiben bei SFTP.
- **Zugangsdaten:** `SecretId` unterscheidet nach Protokoll (FTP-Passwort, S3-Secret-Key zum Access Key und Endpunkt, WebDAV-Passwort). Die bestehenden SFTP-Einträge behalten ihren Namen. Gefragt wird wie bei SFTP über `Interaction::password`, mit dem Protokoll im `Account`.
- **TLS:** rustls mit den Wurzelzertifikaten des Systems, eine Konfiguration für FTPS, S3 und WebDAV. Ein Zertifikat, dem das System nicht traut (selbst signiert, abgelaufen, falscher Name), führt zu einer Rückfrage wie bei unbekannten Host-Keys: Aussteller, Gültigkeit, Namen und SHA-256-Fingerabdruck, „einmal“ oder „merken“. Gemerkte Zertifikate liegen pro Host und Port in `known_certificates` im Datenordner, wie `known_hosts` eine Zeile pro Server; ändert sich ein gemerktes Zertifikat und traut das System dem neuen nicht, wird abgelehnt und gesagt, warum. Unverschlüsseltes FTP und `dav://` gehen nur nach ausdrücklicher Zustimmung pro Server, weil Passwort und Daten dann im Klartext laufen.

Stand: Die Grundlagen sind da (Fähigkeiten, `Remote::destination()`, gemeinsamer Verbindungsaufbau, Zugangsdaten nach Protokoll, TLS mit Rückfrage), ebenso FTP/FTPS mit Testserver, Integrationstests, Protokollwahl in Quick Connect und Favoriten und den Rückfragen in der App. Zweiter Testserver ProFTPD (`MLSD`, `MFMT`); die serverunabhängigen FTP-Tests laufen gegen beide. Er hat drei Eigenheiten aufgedeckt, die ferge jetzt beherrscht: Er gibt auf Datenverbindungen keine neuen TLS-1.3-Tickets aus, rustls nutzt jedes nur einmal, also scheiterte die dritte Datenverbindung (ferge bietet FTP-Servern deshalb TLS 1.2 an, dessen Sitzungen sich beliebig oft fortsetzen lassen, und TLS 1.3 nur Servern ohne 1.2); er verweigert standardmäßig fortgesetzte Uploads (die Datei beginnt dann von vorn); und `MKD` auf einen vorhandenen Ordner meldet Erfolg (ferge prüft vorher). `ferge-bench` misst FTP (`--ftp-only`), gegen `curl`: vsftpd zeigt die ersten Zeilen von `many/` nach rund 260 ms und ist nach rund 340 ms fertig, weil es den Ordner erst ganz liest und sortiert; ProFTPD nach rund 15 ms bzw. 3,7 s (der Server ist langsam, ferge reicht die Zeilen weiter, wie sie kommen). Durchsatz über Loopback auf Höhe von `curl` (Download vsftpd 1,2 GB/s gegen 0,9 GB/s, ProFTPD 1,5 gegen 1,4 GB/s).

S3 ist ebenfalls da: `opendal` (Dienst `s3`) über reqwest mit ferges rustls-Konfiguration, damit unbekannte Zertifikate wie bei FTPS gefragt werden; `ListBuckets`, die Region eines Buckets (`HEAD`, `x-amz-bucket-region`, auch wenn die Adresse eine andere nennt) und die Listings (`ListObjectsV2` mit `encoding-type=url`) fragt ferge selbst, signiert mit `reqsign` wie OpenDAL: OpenDAL kürzt Schlüssel um Leerzeichen an den Enden, ein Objekt `a ` erschiene als `a`, und Öffnen träfe ein anderes. Solche Objekte zeigt ferge, lehnt aber jede Operation darauf ab, weil OpenDAL auch beim Lesen und Schreiben kürzt. Gibt es eine Datei `x` und einen Ordner `x/`, zeigt ferge den Ordner. Antworten, die ganz gelesen werden (alles außer Downloads), sind auf 16 MiB begrenzt. Bucketnamen dürfen nur Buchstaben, Ziffern, `.`, `-` und `_` enthalten; ein Endpunkt, dessen Host mit dem Bucketnamen beginnt, wird OpenDAL so übergeben, dass es ihn nicht kürzt. Eine neue Datei verdeckt nie einen Ordner gleichen Namens; kennt der Server `If-None-Match` nicht, prüft ferge vorher selbst. Multipart-Uploads und -Kopien macht ferge selbst (OpenDAL nennt die Upload-ID nicht und gibt großen Kopien keine Metadaten): Upload-IDs stehen in `s3-uploads` im State-Verzeichnis. Anders als ursprünglich geplant bricht eine Pause den Upload nicht ab, sondern behält seine Teile; nach Pause, Verbindungsverlust oder Neustart fragt ferge den Server, welche Teile da sind (`ListParts`), und lädt nur den Rest, wie SFTP und FTP fortsetzen. Abbrechen, ein Fehlschlag oder ein Neubeginn verwirft genau diese Upload-ID; geht das nicht (Server nicht erreichbar), bleibt sie zum Verwerfen vermerkt und wird beim nächsten Verbinden abgebrochen, auch nach einem Neustart. Kopien über 5 GiB (`UploadPartCopy`) bekommen Content-Type, Content-Encoding, Content-Disposition, Cache-Control und Metadaten der Quelle (Verschlüsselung und Tags nicht). Umbenennen hält die Version der Quelle fest: jede Kopieranfrage verlangt deren ETag (`x-amz-copy-source-if-match`), und gelöscht wird die Quelle nur, wenn sie unmittelbar davor noch dieselbe ist, zusätzlich mit `If-Match`. Restrisiko: Server, die `If-Match` beim Löschen ignorieren (MinIO), löschen eine Ersetzung, die genau zwischen dieser letzten Prüfung und dem Löschen ankommt; vorher stand das Fenster die ganze Kopierdauer offen. Weist ein Server `If-Match` beim Löschen als unbekannt zurück, löscht ferge ohne die Bedingung (geprüft wurde unmittelbar vorher). `stat` fragt Objekt und Ordner zugleich ab (`HEAD` und `LIST`). Damit das bei vielen kleinen Dateien nicht teuer wird: Die Transfer-Engine liest einen Zielordner auf einem Server, in den mindestens 16 Dateien gehen, einmal als Listing und fragt nur bei Namen, die es dort schon gibt, einzeln nach (für alle Protokolle; taucht eine Datei erst nach dem Listing auf, lehnt das Schreiben ab und ferge fragt dann nach); der Writer übernimmt eine Prüfung, die eben erst gemacht wurde; für die Quelle eines Downloads genügt `HEAD` (`Remote::stat_file`). Ein Upload zu S3 kostet so drei Anfragen statt vier (die Prüfung von Datei und Ordner direkt vor dem Schreiben, gleichzeitig, dann `PUT`; geprüft wird auch, wo der Server `If-None-Match` kennt, weil manche es stillschweigend ignorieren), ein Download zwei statt drei. `ferge-bench --s3-only` misst 1.000 Dateien zu 4 KiB: über Loopback hoch rund 0,65 statt 0,75 s, runter rund 0,17 statt 0,22 s; über echte Leitungen zählt die Zahl der Anfragen. Nur ein laufendes ferge führt `s3-uploads` (Dateisperre); ein zweites hält sein Register im Speicher und rührt die Uploads des ersten nicht an. Was dieses zweite beim Beenden noch offen hat (pausiert oder offline aufgegeben), bricht niemand mehr ab: Ohne Lebenszyklus-Regel im Bucket bleiben diese Teile liegen und kosten Speicher. Ein großer Upload prüft vor dem Abschluss noch einmal, ob Datei oder Ordner des Namens inzwischen aufgetaucht sind, damit ein Server, der `If-None-Match` stillschweigend ignoriert, nichts ersetzt; ein kleiner wird nur beim Öffnen geprüft, das Fenster ist dort die Zeit für einen Teil. Ab Teilen über 64 MiB (Dateien über rund 560 GiB) geht wegen der Speichergrenze nur ein Teil zur Zeit. Der Secret Key wird beim Verbinden mit einer signierten Bucket-Liste geprüft; nennt der Server eine andere Region (`AuthorizationHeaderMalformed`), wird für sie neu signiert. Abweichungen vom Plan: Die Region steht als `?region=` in der Adresse statt in einer Migration der Favoriten, so überlebt sie auch gespeicherte Transfers. Bedingte Uploads (`If-None-Match: *`) gehen auch beim Multipart-Abschluss mit; ein Server, der sie mit `NotImplemented` ablehnt, bekommt sie danach nicht mehr. Die Änderungszeit übergibt die Transfer-Engine dem Writer vorab (`FileWriter::keep_modified`), weil S3 sie nur beim Schreiben nimmt; `stat` liefert sie, Listings zeigen die Upload-Zeit. Einen Ordner benennt ferge auf S3 als Transfer mit Fortschritt um (`TransferQueue::enqueue_move`, die Fähigkeit `rename_folders` sagt, wo das nötig ist): Datei für Datei serverseitig kopiert und gelöscht, mit den Rückfragen eines Transfers, danach verschwinden die geleerten Ordner-Marker; bleibt eine Datei übersprungen oder scheitert sie, bleiben ihre Ordner. Ein Verschiebe-Transfer wird nicht für einen Neustart gespeichert: Was verschoben ist, bleibt verschoben, der Rest am alten Ort. Einen Ordner auf oberster Ebene anzulegen legt einen Bucket an (`CreateBucket` in der Region der Adresse, sonst des Endpunkts, die ferge vom Server erfährt, wenn er eine andere verlangt), einen leeren dort zu löschen löscht den Bucket; Buckets umbenennen lehnt ferge mit Erklärung ab, weil S3 Objekte nicht über Bucket-Grenzen umbenennt. Testserver: MinIO veröffentlicht keine Images mehr, das Dockerfile nimmt die statische Binary aus `chainguard/minio` (per Digest gepinnt); HTTPS mit selbst signiertem Zertifikat in Region `eu-central-1` mit `many/` (Größen auf 4 KiB gekappt, sonst wären es 50 GB) und `tree/`, dazu ein zweiter MinIO über HTTP. `ferge-bench --s3-only`: erste Zeilen von `many/` nach rund 40 ms, alle 100.000 nach rund 1,1 s; Durchsatz hoch und runter rund 1,4 GB/s, gleichauf mit `curl --aws-sigv4`.

WebDAV ist da, nicht über `opendal`, sondern als eigener Client über reqwest (mit ferges rustls-Konfiguration) und `quick-xml`: `opendal`s Dienst `webdav` hält einen Upload ganz im Speicher (ein `PUT` aus einem Puffer), liest ein `PROPFIND` erst, wenn es ganz angekommen ist, ersetzt beim Umbenennen immer (`Overwrite: T`) und kennt kein Digest. ferge liest `PROPFIND` (Tiefe 1) als Strom und reicht die Einträge in Stücken von 256 weiter; die 100.000 Einträge von `many/` (76 MB XML) kommen über Loopback in rund 0,3 s, die ersten nach rund 7 ms. Durchsatz über Loopback (256 MiB): hoch rund 510 MB/s, runter rund 850 MB/s, gleichauf mit `curl`; 1.000 kleine Dateien hoch in rund 0,39 s, runter in rund 0,14 s. Ein Element darf höchstens 64 KiB Text haben, zwischen zwei `<` oder `>` höchstens 1 MiB stehen, die Antwort höchstens 32 Ebenen tief verschachtelt sein; ein Eintrag zählt nur, wenn sein `href` genau im gelisteten Ordner liegt (erst geteilt, dann dekodiert, damit `a%2Fb` kein Ordner `a` wird). Uploads streamen (`PUT` mit der Größe, wo die Kopie sie kennt, weil manche Server kein Chunked Encoding nehmen und manche PHP-Installationen solche Uploads leer speichern; eine Datei, die während des Hochladens wächst oder schrumpft, scheitert deshalb mit einer Meldung, statt abgeschnitten anzukommen), mit `If-None-Match: *` und einer Prüfung vorher für Server, die es ignorieren; fortsetzen lässt sich ein Upload nicht, ein Download schon (Range). Umbenennen ist `MOVE` mit `Overwrite: F`, mit `T` nur beim Ersetzen einer Datei, nie eines Ordners (`T` löscht ihn samt Inhalt); `DELETE` löscht eine Datei nur, wenn dort kein Ordner steht, einen Ordner nur, wenn er leer ist, wobei jeder Eintrag zählt, auch einer, den ferge nicht zeigt (zwischen Prüfung und Löschen liegt eine Anfrage). Eine `PROPFIND`-Antwort, die etwas unter anderem Namen meldet (Server ohne Groß- und Kleinschreibung), gilt nie als „nichts da“. Anmeldung mit Digest (MD5 oder SHA-256, `qop=auth`, ein veraltetes Nonce wird erneuert und die Anfrage wiederholt) oder Basic, was der Server anbietet, und erst, wenn er danach fragt: Ist der Startordner ohne Anmeldung lesbar, das Schreiben aber nicht, fragt ferge beim ersten Schreiben nach dem Passwort und wiederholt die Anfrage; ein Upload hält dafür seine ersten 8 MiB vor, weil der Server vor dem Inhalt antwortet. Gefragt wird nur, wenn ferge das angebotene Verfahren kann; ohne Benutzer in der Adresse sagt ferge, dass einer hineingehört. Zeiten nimmt nur, wer `X-OC-Mtime` beim Hochladen versteht (Nextcloud, ownCloud); nachträglich setzen kann WebDAV sie nicht. Pfade sind die Pfade der URLs; Nextcloud erreicht man mit dem Startordner `/remote.php/dav/files/<user>`. Testserver: Apache mit `mod_dav` in einem eigenen Debian-Image, über HTTPS mit Basic, über HTTP mit Digest; auf Alpine antwortet Apache auf parallele Schreibzugriffe mit 500, weil seine Sperrdatenbank (gdbm) keinen zweiten Zugriff zulässt.

**FTP/FTPS** (`suppaftp` mit tokio und rustls)

- Listing über `MLSD`, sonst `LIST` mit dem Unix- und dem DOS-Format, Zeitstempel über `MLSD` oder `MDTM`. Das Listing wird beim Lesen in Stücken an die UI gereicht.
- Ein Steuerkanal für den Browser, eigene Verbindungen für Transfers (FTP kann pro Verbindung nur eine Datei übertragen); Passiv-Modus (`EPSV`, sonst `PASV`), TLS-Session-Wiederverwendung auf dem Datenkanal, weil vsftpd und andere sie verlangen.
- Fortsetzen mit `REST` + `STOR` bzw. `RETR`, Umbenennen mit `RNFR`/`RNTO` (ohne Überschreiben vorher geprüft), Zeitstempel mit `MFMT`, wo angeboten, Rechte mit `SITE CHMOD`, Keepalive mit `NOOP`.
- Testserver: vsftpd mit explizitem und implizitem TLS und einem selbst signierten Zertifikat, dazu ProFTPD für `MLSD`, Passivports fest gemappt, dieselben Fixtures `many/` und `tree/` wie beim SSH-Server.

**S3** (`opendal`, Dienst `s3`)

- Endpunkte für AWS, R2, B2 und MinIO; Region aus der Adresse oder vom Server ermittelt. Pfad-Stil, für AWS virtuelle Hosts.
- `/` zeigt die Buckets (`ListBuckets`, falls der Schlüssel das darf; sonst muss der Bucket in der Adresse stehen), darunter Präfixe als Ordner. Listings kommen seitenweise (1000 Einträge) und damit gestreamt.
- Ordner anlegen legt ein leeres `prefix/`-Objekt an, Löschen eines Ordners entfernt es. Umbenennen ist serverseitiges Kopieren und Löschen; Ordner umbenennen geht nur als Transfer mit Fortschritt, nicht als stilles „Rename“.
- Große Dateien als Multipart-Upload mit mehreren Teilen gleichzeitig. Pause und ein Verbindungsverlust behalten die Teile auf dem Server, damit der Upload dort weitergeht (`ListParts`); Abbrechen, ein Fehlschlag oder ein Neubeginn verwirft ihn (`AbortMultipartUpload`), damit keine unsichtbaren Teile Speicher kosten, und ferge merkt sich offene Uploads über einen Neustart hinweg, um sie fortzusetzen oder aufzuräumen.
- Änderungszeit: Listings zeigen `LastModified` (die Upload-Zeit). Beim Hochladen schreibt ferge die Änderungszeit der Quelle als `x-amz-meta-mtime` (wie rclone); der Inspector zeigt sie.
- Testserver: MinIO mit einem Bucket, der `many/` und `tree/` enthält, und einem zweiten, leeren.

**WebDAV** (eigener Client über `reqwest` und `quick-xml`, siehe Stand oben)

- `PROPFIND` mit `Depth: 1`, Umbenennen mit `MOVE` (`Overwrite: F` bzw. `T`), Ordner mit `MKCOL`. Zeitstempel nur, wo der Server sie annimmt (Nextcloud und ownCloud über `X-OC-Mtime`).
- `opendal` liefert große `PROPFIND`-Antworten nicht in Stücken; ferge liest sie selbst mit `quick-xml` als Strom, damit die ersten Zeilen erscheinen, bevor die Antwort vollständig ist.
- Testserver: Apache mit `mod_dav` über HTTP und HTTPS (selbst signiert), mit Basic- und Digest-Anmeldung.

**Oberfläche**

- Quick Connect und der Favoriten-Dialog bekommen eine Protokollwahl (`style::segmented`: SFTP, FTP, S3, WebDAV); die Felder folgen dem Protokoll (bei S3 Endpunkt, Access Key, Secret Key, Bucket, Region). Eine eingetippte Adresse wählt das Protokoll selbst.
- Listen und Tabs zeigen das Protokoll mit einem Symbol; der Verbindungsfehler sagt, was auf welcher Ebene scheiterte (DNS, TCP, TLS, Anmeldung, Rechte).

**Tests und Messung:** Jedes Backend läuft durch dieselbe Testsammlung für `Remote` (Listing, Lesen ab Offset, Schreiben, Konflikte, Umbenennen, Löschen, böse Namen) und durch die Transfertests gegen die Container; sie sind `#[ignore]`d wie die SFTP-Tests und laufen in CI. `ferge-bench` misst für jedes Protokoll die ersten Zeilen und das ganze Listing von `many/` sowie den Durchsatz (256 MiB hoch und runter, verglichen mit `curl` bzw. `lftp`).

Fertig, wenn: ferge mit allen vier Protokollen gegen die Testcontainer verbindet, `many/` überall flüssig zeigt, Dateien und Ordner zwischen beliebigen zwei Seiten kopiert (auch FTP nach S3), Transfers nach einer verlorenen Verbindung und nach einem Neustart weiterlaufen, und unbekannte Zertifikate genauso sorgfältig behandelt werden wie unbekannte Host-Keys.

### Phase 5 – Sync

Richtungen Upload, Download, Mirror. Vorschau als Dry-Run vor der Ausführung, Löschregeln, Ignore-Muster.

**Begriffe:** Ein Sync gleicht einen Zielordner an einen Quellordner an, zwischen zwei beliebigen Seiten wie ein Transfer (lokal, SFTP, FTP, S3, WebDAV). Upload und Download sind dasselbe in zwei Richtungen: Quelle ist der Bereich, aus dem der Sync gestartet wird, Ziel der andere, umkehrbar im Dialog. Zwei Modi: **Aktualisieren** kopiert neue und geänderte Dateien und löscht nichts; **Spiegeln** löscht zusätzlich im Ziel, was es in der Quelle nicht gibt.

**Vergleich:** Größe und Änderungszeit, mit 2 s Toleranz (FAT, FTP ohne Sekunden). Kopiert wird, was im Ziel fehlt, eine andere Größe hat oder in der Quelle neuer ist. Ist das Ziel neuer bei gleicher Größe, gilt die Datei als gleich: Ziele, die keine Zeiten annehmen (WebDAV), tragen die Zeit des Hochladens und wären sonst bei jedem Sync wieder dran. Ist das Ziel neuer und die Größe anders, hat dort jemand geändert, wo das Ziel Zeiten setzt (lokal, SFTP, FTP): Aktualisieren lässt die Datei und zeigt sie als „im Ziel neuer“, Spiegeln ersetzt sie und weist das in der Vorschau eigens aus. Wo die Listings des Ziels zeigen, wann hochgeladen wurde (S3, WebDAV), heißt eine andere Größe einfach „geändert“. Listings, die nur Minuten oder den Tag nennen (FTP mit `LIST`), ergänzt ferge um die genaue Zeit der Datei, wo nur sie den Ausschlag gäbe. Ist die Quelle S3 oder WebDAV, nennen ihre Listings die Upload-Zeit: Eine Datei gleicher Größe gilt dort als unverändert, weil sie sonst immer neuer aussähe als jede Kopie. Inhalte werden nicht verglichen (das hieße, alles zu lesen); eine Änderung bei gleicher Größe und älterer Zeit als im Ziel (bei S3- und WebDAV-Quellen jede Änderung bei gleicher Größe) bleibt unbemerkt. Datei gegen Ordner unter einem Namen ist ein Konflikt, der gezeigt und nicht angefasst wird. Symlinks auf Dateien zählen als Dateien, auf Ordner werden sie übersprungen.

**Ignore-Muster:** Zeilen wie in `.gitignore`, eine Teilmenge: `*` und `?` innerhalb eines Namens, `**` über Ordner hinweg, `#` für Kommentare. Ein Muster ohne `/` gilt für Namen in jeder Tiefe, eines mit `/` relativ zum Sync-Ordner, ein `/` am Ende nur für Ordner. Verneinung (`!`) gibt es nicht; solche Zeilen meldet die Vorschau. Ignoriertes wird weder kopiert noch gelöscht, auf beiden Seiten; `.ferge-part`-Dateien sind immer ignoriert.

**Löschregeln:** Gelöscht wird nur beim Spiegeln, nur was die Vorschau zeigte, und erst, wenn alle Kopien fertig sind und keine scheiterte. Vor dem Löschen listet ferge jeden betroffenen Ordner einmal neu und löscht eine Datei nur, wenn sie dort noch Größe und Zeit aus der Vorschau hat (dieselbe Art Angabe: ein S3-Listing nennt die Upload-Zeit, `stat` die eigene); sonst bleibt sie und wird gemeldet. Ordner werden gelöscht, wenn sie danach leer sind; einer, der Ignoriertes enthält, bleibt. Konnte ein Ordner der Quelle nicht gelesen werden, bricht der Vergleich ab, statt ihn für leer zu halten, und damit alles darunter im Ziel zu löschen. Weil manche Server einen unlesbaren Ordner als leer melden (vsftpd: `226 Transfer done (but failed to open directory)`), fragt ferge vor dem Spiegeln die Quelle nach dem, was es löschen würde (alles, bei mehr als 200 eine gleichmäßig verteilte Auswahl); ist etwas davon dort, bricht der Vergleich ab. Was die Quelle überspringt (Links auf Ordner, kaputte Links, Sonderdateien), bleibt unter diesem Namen auch im Ziel. Ein Sync eines Ordners in sich selbst, in einen eigenen Unterordner oder umgekehrt wird abgelehnt, ebenso einer der Bucket-Liste von S3 (er legte Buckets an oder löschte sie). Ersetzt wird eine Datei nur, wenn sie im Ziel noch so ist wie im Vergleich (Größe, und Zeit, wo das Ziel Zeiten setzt); sonst bleibt sie und wird gemeldet. Bricht beim Löschen die Verbindung ab, hält der Sync an und löscht weiter, wenn sie wieder steht. Würde Spiegeln mehr als die Hälfte der Dateien im Ziel löschen (und mindestens 20), warnt die Vorschau, und Start verlangt eine eigene Bestätigung.

**Vorschau (Dry-Run):** Der Vergleich ändert nichts. Er listet beide Bäume, je Ordner Quelle und Ziel zugleich und mehrere Ordner gleichzeitig, und zeigt Zahlen und Listen je Aktion: neu, geändert, im Ziel neuer, zu löschen, Konflikte, Probleme, mit den Bytes, die zu kopieren sind. Start führt genau diese Vorschau aus, ohne neuen Vergleich.

**Ausführung:** Als Transfer in der Transfer-Leiste mit Fortschritt, Pause und Abbrechen. Die Kopien laufen wie jeder Transfer, über `.ferge-part`-Dateien oder atomar, zwischen zwei Servern auch direkt; Ersetzen ist in der Vorschau entschieden und fragt nicht mehr. Die Löschungen kommen danach und zählen im Fortschritt als Dateien ohne Bytes. Ein Sync wird nicht für einen Neustart gespeichert; ein neuer Vergleich setzt dort an, wo er stand.

**Oberfläche:** „Synchronisieren…“ in der Befehlspalette und im Menü der Pfadleiste, bei zwei Bereichen: Quelle ist der aktive Bereich, Ziel der andere. Ein Dialog mit Richtung (umkehrbar), Modus, Ignore-Mustern (die zuletzt benutzten, vorbelegt mit `.DS_Store`, `Thumbs.db`, `desktop.ini`), „Vergleichen“, danach der Vorschau mit den Zahlen und aufklappbaren Listen und „Synchronisieren“.

Stand: Vergleich (`ferge_core::sync`), Ausführung (`TransferQueue::enqueue_sync`) und Dialog sind da, wie oben beschrieben. Derselbe Rundlauf läuft gegen jedes Protokoll der Testserver: einen Baum spiegeln, direkt danach nichts mehr finden, dann eine Änderung und eine Löschung erkennen und ausführen. Offen: der Modus ist in der Oberfläche nur mit der Maus wählbar (wie alle `segmented`-Auswahlen); ein Vergleich von `many/` gegen eine veränderte Kopie als Messung in `ferge-bench`; zwischen dem neuen Listing eines Ordners und dem Löschen seiner Dateien liegt bei großen Ordnern auf langsamen Servern Zeit, in der eine Änderung unbemerkt bliebe; eine Umbenennung nur in Groß- und Kleinschreibung erscheint auf Zielen ohne Unterscheidung (macOS, Windows) als neu plus gelöscht und kommt dort nie durch (sicher, aber hartnäckig).

Fertig, wenn: Ein Ordner von `many/` wird gegen eine leicht veränderte Kopie auf jedem Protokoll verglichen, die Vorschau stimmt Datei für Datei mit dem überein, was danach geschieht, Spiegeln löscht nichts Ignoriertes und nichts, was sich seit der Vorschau geändert hat, und ein zweiter Vergleich direkt danach findet nichts mehr zu tun.

### Phase 6 – Komfort und Auslieferung

Remote-Datei im externen Editor öffnen mit Auto-Upload beim Speichern, Info- und Rechte-Inspector, Paketierung (AUR, Flatpak, signiertes macOS-Bundle).

Terminal: ferge baut kein eigenes Terminal ein (die Emulation gäbe es fertig, etwa `alacritty_terminal` oder libghostty-vt, aber Zeichnen, Eingabe und Fokus in GPUI wären ein eigenes Projekt), sondern öffnet das des Systems im gezeigten oder ausgewählten Ordner: über den Button in der Toolbar, die Kontextmenüs, die Befehlspalette und Strg/Cmd+Shift+T. Lokal startet es im Ordner, für SFTP-Server über das `ssh` des Systems mit Host bzw. Alias, Port, Benutzer, Schlüssel und `-F` des Panes, sodass Jump-Hosts und Agent wie in der Shell gehen; Passwörter fragt `ssh` selbst. Auf dem Server sieht die Login-Shell (auch fish oder csh) nur ein Wort in einfachen Anführungszeichen ohne eigene Escapes: `sh` dekodiert den Pfad aus Oktal-Escapes, wechselt hinein und ersetzt sich durch die Login-Shell des Benutzers. Welches Terminal: unter Linux `$TERMINAL`, sonst `xdg-terminal-exec`, sonst das der Desktop-Umgebung, sonst das erste installierte bekannte (Ghostty, kitty, foot, Alacritty, WezTerm, Konsole, GNOME Terminal, Xfce Terminal, xterm), jeweils mit dessen Optionen für Ordner und Befehl; unter macOS eine `.command`-Datei, die sich selbst löscht und in dem Programm aufgeht, das der Benutzer dafür gewählt hat. FTP, S3 und WebDAV haben keine Shell und bieten es nicht an. Offen: ein Terminal als root, wenn das Pane als root arbeitet; ferge als Flatpak braucht dafür `flatpak-spawn --host`.

Als root arbeiten: Ein Pane wechselt per Klick auf root, ohne Root-Login und ohne Einrichtung auf dem Server. ferge startet über die bestehende SSH-Verbindung zusätzliche SFTP-Kanäle mit `sudo sftp-server` (Pfad automatisch ermittelt, Passwort nur wenn sudo es verlangt, vorher mit `sudo true` geprüft) und hält das Passwort danach nicht im Speicher.

## Risiken

- **GPUI-API vor 1.0.** Doku dünn, oft hilft nur der Quellcode von Zed und `gpui-component`. Versionen pinnen, Upgrades als eigene Aufgabe.
- **Drag-out von Remote-Dateien** in den Dateimanager: Datei existiert lokal noch nicht, Mechanismus pro Plattform verschieden. Früh als Spike prototypen.
- **Resume und Fehlerfälle.** Verbindungsabbruch mitten im Transfer, halbe Dateien, FTP-Server-Eigenheiten. Integrationstests gegen echte Server in Containern von Anfang an.
- **Abgekoppelte Aufträge auf fremden Servern.** Manche Systeme beenden Prozesse beim Abmelden (systemd `KillUserProcesses`, Container ohne Init). Früh auf den gängigen Distributionen prüfen; wenn es nicht überlebt, zeigt ferge vorher an, dass der Transfer das Zuklappen nicht übersteht.
- **macOS-Feeling.** Native Menüs und Shortcuts gezielt nachziehen, sobald Linux steht.
