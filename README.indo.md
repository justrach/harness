<p align="center"><img src="docs/brand/harness-icon.png" alt="Ikon aplikasi CodeGraff" width="112"></p>

<h1 align="center">CodeGraff</h1>
<p align="center">by Standard Harness</p>

<p align="center">Ruang kerja native untuk agen pemrograman di perangkat Anda.</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.de.md">Deutsch</a> · <a href="README.es.md">Español</a> · <a href="README.hindi.md">हिन्दी</a> · <a href="README.thai.md">ไทย</a> · Bahasa Indonesia · <a href="README.malay.md">Bahasa Melayu</a></p>

Aplikasi CodeGraff menyatukan **graff**, Claude Code, Codex, Cursor, Devin,
Grok, Hermes, Pi, OpenCode, dan Antigravity dalam satu aplikasi desktop.
Mulai secara lokal tanpa akun. Aktifkan sinkronisasi saat Anda ingin mengikuti
sesi dari perangkat lain yang tepercaya.

## Di dalam CodeGraff

| Pilih agen | Bekerja dengan graff |
| :---: | :---: |
| <img src="docs/media/readme/codegraff-agents-dark.png" alt="Pengaturan agen CodeGraff terbaru dalam tema CodeGraff Dark" width="520"> | <img src="docs/media/readme/codegraff-chat-dark.png" alt="Contoh percakapan graff dalam tema CodeGraff Dark" width="520"> |

Pilih model, tinjau perubahan di samping percakapan, serta buka berkas dan
peramban tanpa meninggalkan aplikasi. Desktop memakai Rust/GPUI; pendamping
iOS memakai SwiftUI untuk menampilkan sesi tersinkron.

### Terhubung dengan graff

Aplikasi CodeGraff memiliki adaptor khusus untuk [graff](https://github.com/justrach/codegraff).
Lambang dan ilustrasi di bawah berasal dari proyek graff. Atribusinya ada
di [pemberitahuan pihak ketiga](THIRD_PARTY_NOTICES.md).

<p align="center"><img src="docs/brand/codegraff-emblem.png" alt="Lambang CodeGraff" width="92"> <img src="docs/brand/codegraff-workshop.png" alt="Ilustrasi bengkel CodeGraff" width="188"></p>

## Jalankan dari sumber

Gunakan versi Rust dalam [`rust-toolchain.toml`](rust-toolchain.toml).

| Platform | Perintah |
| --- | --- |
| macOS | `./scripts/run-macos-dev.sh` |
| Linux | `cargo build -p harness && ./target/debug/harness` |
| Windows | `cargo run --locked -p harness` |

Skrip macOS membuka `target/macos-dev/Harness.app`. Jalankan
`./scripts/dev-demo.sh` untuk demo offline dengan sesi contoh. Petunjuk
[Windows](docs/reference/windows-development.md) dan [peramban Linux](docs/reference/linux-browser.md)
tersedia terpisah.

## Cara kerja

Setiap desktop menjalankan mesin sendiri dan menyimpan sesi lokal di perangkat
tersebut. `harness` membuka GUI; `harness headless` menjalankan mesin tanpa
jendela. Agen yang terpasang ditemukan melalui `PATH`. Lihat
[arsitektur](ARCHITECTURE.md) untuk rincian.

Sinkronisasi bersifat opsional. Hentikan mesin sebelum beralih ke akun sinkron:

```sh
harness daemon stop
harness login
harness daemon start
```

Perangkat dalam akun yang sama dapat membaca dan menulis berkas ruang kerja
perangkat lain. **Show ignored files** juga membuka akses ke berkas seperti
`.env`; masuklah hanya di perangkat yang Anda percayai. Sesi lokal lama tetap
ada di profil lokal. Jalankan `harness logout`, lalu mulai ulang mesin untuk
kembali ke profil tersebut.

## Lisensi

CodeGraff tersedia dengan [GNU Affero General Public License versi 3 yang
dimodifikasi](LICENSE) (AGPL-3.0 dengan ketentuan tambahan), disusun dengan cara
yang sama seperti lisensi [CodeGraff](https://github.com/justrach/codegraff).
Penggunaan lewat jaringan memicu Pasal 13. Standard Harness Pte. Ltd., Rach
Pradhan (justrach) dan Yu Xi Lim (yxlyx) mencadangkan hak untuk menawarkan versi
proprietari atau hosted atas kontribusi Harness asli yang mereka miliki. Lisensi
AGPL penerima bersifat permanen kecuali penerima sendiri melanggarnya. Izin
komersial tanpa copyleft hanya ada jika ketiganya memberikannya bersama secara
tertulis, dan dapat dicabut. Materi lain tetap membawa hak cipta dan lisensi
asalnya. Lihat [pemberitahuan pihak ketiga](THIRD_PARTY_NOTICES.md).

**Perusahaan memerlukan lisensi komersial.** Setiap versi setelah v0.2.108
menambahkan satu ketentuan. Organisasi Anda, dihitung bersama organisasi yang
mengendalikannya, yang dikendalikannya, atau yang berada di bawah pengendalian
yang sama dengannya,
memerlukan lisensi komersial untuk penggunaan CodeGraff apa pun (termasuk di
mesin, cloud, CI, dan jaringannya sendiri) jika memenuhi **salah satu** dari:

- telah menghimpun lebih dari **US$500 ribu** secara total dari investor atau
  pemberi pinjaman;
- kekayaan bersih atau valuasi terakhirnya lebih dari **US$500 ribu**;
- pendapatan kotornya lebih dari **US$100 ribu** pada tahun fiskal terakhir
  atau dalam periode 12 bulan mana pun.

Perusahaan yang melewati salah satu batas wajib menghubungi kami dalam 5 hari
kerja. Perorangan selalu memakai CodeGraff di bawah AGPL, berapa pun
penghasilannya, begitu pula organisasi yang tidak memenuhi satu pun ketentuan
ini. Versi hingga v0.2.108 tetap memakai lisensi yang menyertainya saat rilis.
Ragu? Anggap Anda tercakup dan hubungi [rach@standardharness.com](mailto:rach@standardharness.com).
