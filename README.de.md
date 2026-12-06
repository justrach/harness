<p align="center"><img src="docs/brand/harness-icon.png" alt="CodeGraff-App-Symbol" width="112"></p>

<h1 align="center">CodeGraff</h1>
<p align="center">by Standard Harness</p>

<p align="center">Ein nativer Arbeitsbereich für die Coding-Agents auf deinen Geräten.</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · Deutsch · <a href="README.es.md">Español</a> · <a href="README.hindi.md">हिन्दी</a> · <a href="README.thai.md">ไทย</a> · <a href="README.indo.md">Bahasa Indonesia</a> · <a href="README.malay.md">Bahasa Melayu</a></p>

Die CodeGraff-App vereint **graff**, Claude Code, Codex, Cursor, Devin, Grok,
Hermes, Pi, OpenCode und Antigravity in einer Desktop-Oberfläche. Du kannst
ohne Konto lokal beginnen und später Sitzungen mit vertrauenswürdigen Geräten
synchronisieren.

## Ein Blick in die App

| Agents auswählen | Mit graff arbeiten |
| :---: | :---: |
| <img src="docs/media/readme/codegraff-agents-dark.png" alt="Aktuelle Agent-Einstellungen im CodeGraff-Dark-Design" width="520"> | <img src="docs/media/readme/codegraff-chat-dark.png" alt="Beispielgespräch mit graff im CodeGraff-Dark-Design" width="520"> |

Modell und Arbeitsverzeichnis auswählen, Änderungen neben dem Chat prüfen
und Dateien oder den Browser direkt in CodeGraff öffnen. Die Desktop-App nutzt
Rust und GPUI; die iOS-App zeigt synchronisierte Sitzungen in SwiftUI an.

### Mit graff verbunden

Die CodeGraff-App enthält einen eigenen Adapter für [graff](https://github.com/justrach/codegraff).
Symbol und Illustration unten stammen aus dem graff-Projekt; ihre Herkunft
steht in den [Hinweisen zu Drittanbietern](THIRD_PARTY_NOTICES.md).

<p align="center"><img src="docs/brand/codegraff-emblem.png" alt="CodeGraff-Symbol" width="92"> <img src="docs/brand/codegraff-workshop.png" alt="CodeGraff-Werkstatt" width="188"></p>

## Aus dem Quellcode starten

Verwende die Rust-Version aus [`rust-toolchain.toml`](rust-toolchain.toml).

| System | Befehl |
| --- | --- |
| macOS | `./scripts/run-macos-dev.sh` |
| Linux | `cargo build -p harness && ./target/debug/harness` |
| Windows | `cargo run --locked -p harness` |

Das macOS-Skript startet `target/macos-dev/Harness.app`. Für eine Offline-Demo
mit Beispielsitzungen: `./scripts/dev-demo.sh`. Hinweise zu [Windows](docs/reference/windows-development.md)
und zum [Linux-Browser](docs/reference/linux-browser.md) stehen in der Dokumentation.

## So funktioniert CodeGraff

Jeder Desktop betreibt eine eigene Engine und speichert lokale Sitzungen selbst.
`harness` öffnet die Oberfläche; `harness headless` betreibt die Engine ohne
Fenster. Installierte Agents werden auf `PATH` gefunden und in Einstellungen →
Agents angezeigt. Mehr dazu: [Architektur](ARCHITECTURE.md).

Die Synchronisierung ist optional. Für den Wechsel zu einem synchronisierten
Profil die Engine zuerst anhalten:

```sh
harness daemon stop
harness login
harness daemon start
```

Geräte desselben Kontos können entfernte Arbeitsverzeichnisse lesen und
schreiben. **Show ignored files** umfasst auch ignorierte Dateien wie `.env`.
Melde deshalb nur Geräte an, denen du vertraust. Lokale Sitzungen bleiben im
lokalen Profil; mit `harness logout` und einem Neustart kehrst du dorthin zurück.

## Lizenz

CodeGraff steht unter der [modifizierten GNU Affero General Public License,
Version 3](LICENSE) (AGPL-3.0 mit zusätzlichen Bedingungen), aufgebaut wie die
Lizenz von [CodeGraff](https://github.com/justrach/codegraff). Die Nutzung über
ein Netzwerk löst Abschnitt 13 aus. Standard Harness Pte. Ltd., Rach Pradhan
(justrach) und Yu Xi Lim (yxlyx) behalten sich vor, proprietäre oder gehostete
Versionen der eigenen Harness-Beiträge anzubieten. Die AGPL-Lizenz eines
Empfängers gilt dauerhaft, solange er sie nicht verletzt. Eine kommerzielle
Erlaubnis ohne Copyleft gibt es nur, wenn alle drei sie gemeinsam schriftlich
erteilen; sie ist widerrufbar. Frühere und fremde Beiträge behalten ihre
jeweiligen Hinweise und Lizenzen. Siehe
[Hinweise zu Drittanbietern](THIRD_PARTY_NOTICES.md).

**Unternehmen brauchen eine kommerzielle Lizenz.** Jede Version nach v0.2.108
enthält eine zusätzliche Bedingung. Ihre Organisation braucht, zusammen mit den Organisationen gerechnet, die sie
beherrschen, von ihr beherrscht werden oder mit ihr unter gemeinsamer
Beherrschung stehen, eine kommerzielle Lizenz für jede
Nutzung von CodeGraff (auch auf eigenen Rechnern, in der Cloud, in CI und im
eigenen Netzwerk), wenn sie **eine** dieser Bedingungen erfüllt:

- sie hat insgesamt mehr als **500.000 US-Dollar** von Investoren oder
  Kreditgebern aufgenommen;
- ihr Reinvermögen oder ihre letzte Bewertung liegt über **500.000 US-Dollar**;
- ihre Bruttoeinnahmen lagen im letzten Geschäftsjahr oder in einem beliebigen
  Zeitraum von 12 Monaten über **100.000 US-Dollar**.

Ein Unternehmen, das eine dieser Grenzen überschreitet, muss sich innerhalb von
5 Arbeitstagen bei uns melden. Privatpersonen nutzen CodeGraff immer unter der
AGPL, unabhängig von ihrem Einkommen, ebenso Organisationen, die keine dieser
Bedingungen erfüllen. Versionen bis v0.2.108 behalten die Lizenz, mit der sie
veröffentlicht wurden. Unsicher? Behandeln Sie sich als erfasst und schreiben Sie an
[rach@standardharness.com](mailto:rach@standardharness.com).
