<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

README berbahasa Inggris adalah acuan kanonis; jika ada perbedaan, lihat versi aslinya. Terjemahan ini tidak berarti antarmuka produk telah dilokalkan.

<!-- English source: README.md at fb21ebd5fedff4bb2824f17a302a12a426e7bdd8 (blob 973fc01e64c9ba9bc5f31e8041afd6e2d2ce04dc). -->

![Agent Harness — Jalankan sesi yang dapat Anda periksa.](assets/masthead.svg)

**Bangun tim agen yang mampu melanjutkan pekerjaan dari titik terakhir.**

Harness yang dihosting sendiri menjalankan agen dengan peran, model, dan izin terpisah. Biarkan satu agen membuat perubahan dan agen lain meninjaunya secara independen; simpan riwayat tugas sehingga Anda dapat memeriksa hasil dan melanjutkan pekerjaan nanti. Mulailah dengan satu agen, lalu tambahkan rekan tim ketika tugas membutuhkan sudut pandang lain.

Kode sumber v0.3.0 menyertakan UI terminal layar penuh. [Coba UI terminal](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[Bangun tim](#build-a-team-with-a2a) · [Instal Harness](#install-from-source) · [Jalankan tugas pertama](#run-a-read-only-task) · [Gunakan di Neovim](docs/EDITORS.md) · [Semua panduan](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

<a name="what-you-can-do-with-it"></a>

## Yang dapat Anda lakukan

**Rilis perubahan kecil dengan tinjauan kedua.** Minta agen koordinator mengatur perbaikan pesan kesalahan agar lebih jelas. Ia dapat menyerahkan penyuntingan kepada agen pelaksana, mengirim hasilnya kepada peninjau dengan akses hanya-baca, dan mengembalikan temuan agar Anda dapat menindaklanjutinya. Peninjau bisa mencari pengujian yang kurang tanpa dapat menulis ulang patch.

**Lanjutkan daftar periksa rilis besok.** Minta agen memeriksa apa yang sudah siap dan apa yang masih membutuhkan perhatian. Jika sesi berakhir di tengah tugas, Anda dapat kembali untuk melihat apa yang benar-benar dijalankan dan membedakan pekerjaan yang selesai dari pekerjaan yang masih harus diverifikasi.

**Mulai dengan satu agen.** Anda tidak perlu menyiapkan tim hanya untuk menanyakan di mana perubahan seharusnya dibuat. Coba tugas hanya-baca terlebih dahulu, lalu tambahkan pelaksana atau peninjau terpisah bila pekerjaan membutuhkannya.

<a name="build-a-team-with-a2a"></a>

## Bangun tim dengan A2A

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) memungkinkan satu agen menyerahkan tugas ke agen lain dan mendapatkan ID tugas yang dapat diperiksa nanti. Agen lain berjalan dengan model, instruksi, ruang kerja, dan izinnya sendiri. Ia menerima deskripsi tugas yang Anda setujui, bukan seluruh percakapan koordinator atau akses ke alatnya.

**Mengapa ini penting:** Anda dapat memberi akses tulis kepada agen penyunting dan mempertahankan peninjau dalam mode hanya-baca. Koordinator dapat memperoleh status dan temuan peninjau bahkan setelah sesinya sendiri dimulai ulang, asalkan penyerahan awal tercatat. Laporan penyelesaian bukan bukti bahwa patch benar, dan penyerahan yang tidak pasti tidak dikirim ulang secara diam-diam. Itulah perbedaan antara tim dengan tanggung jawab jelas dan percakapan panjang tempat satu model memainkan semua peran.

[Siapkan koordinator dan peninjau](docs/PROTOCOLS.md#independent-a2a-peers) · [Coba grup pelaksana bawaan](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

<a name="keep-longer-work-on-track"></a>

## Jaga agar pekerjaan panjang tetap terarah

- **Lanjutkan tanpa memulai dari awal.** Setelah proses berakhir, buka catatan sesi untuk melihat apa yang dijalankan, apa yang selesai, dan apa yang perlu diperiksa. Lanjutkan sesi yang sama daripada mengulangi tindakan dengan hasil yang tidak diketahui.
- **Pertahankan konteks penting.** Sesi yang didukung dapat menyimpan checkpoint tujuan, berkas yang diubah, hasil yang diverifikasi, dan langkah berikutnya sambil mempertahankan catatan asli. [Lihat cara kerja checkpoint](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Tentukan arti selesai.** Dalam [alur kerja tujuan Workboard](docs/OPERATIONS.md#inspect-a-durable-goal) opsional, suatu tujuan dapat menunggu tinjauan independen. Saat dilanjutkan secara eksplisit, Harness memeriksa hasil yang tercatat alih-alih langsung menerima klaim agen bahwa pekerjaan sudah selesai.

<a name="work-directly-in-your-terminal"></a>

### Bekerja langsung di terminal

Di UI terminal, perluas setiap giliran percakapan untuk melihat alat mana yang dijalankan dan apakah sudah selesai. Buka kembali sesi sebelumnya dan lanjutkan dari kolom masukan yang sama.

**Pratinjau kode sumber.** A2A saat ini menghubungkan peer bernama di mesin yang sama. Uji coba patch lokal dan pemulihan tujuan merupakan alur kerja terpisah, bukan janji eksekusi tim tanpa pengawasan. Periksa [alur kerja yang telah diuji dan batasannya](docs/QUALIFICATION.md) sebelum mengandalkannya.

<a name="what-you-can-do"></a>

Harness adalah runtime agen dalam [infrastruktur tim agen Soulsteads](https://github.com/soulsteads/soulsteads). Ia menjalankan sesi menggunakan endpoint model kompatibel OpenAI dengan kemampuan pemanggilan alat yang Anda sediakan; Workboard adalah lapisan tujuan dan tugas bersama yang opsional. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) menyimpan instruksi dan keterampilan agen; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) membawa agen yang didukung ke obrolan. Keduanya tidak wajib.

<a name="get-started"></a>

## Mulai

<a name="install-harness"></a>

### Instal Harness

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Instal CLI stabil terbaru yang telah dipublikasikan di Linux atau macOS. Tidak perlu clone atau membangun dari kode sumber:

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

Jalankan kembali pemasang untuk memperbarui CLI di lokasi standar `~/.soulsteads/bin`; pengaturan dan sesi tetap tersimpan. Versi stabil terbaru dipilih secara default. Tambahkan `-s -- --version vX.Y.Z` setelah `bash` untuk mempertahankan versi tertentu. Build dari sumber (`-s -- --source`) dan lokasi pemasangan khusus tidak menimpa eksekutabel yang berbeda.

Atau instal dengan Homebrew:

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

Jalankan perintah PATH yang ditampilkan jika diperlukan, lalu periksa `soulsteads-harness --version`.
[Paket native dan persyaratan platform](docs/native-releases.md) · [Bangun dari kode sumber](docs/START-HERE.md#install-from-source)
[Prarilis v0.1.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0) awal tetap hanya tersedia sebagai kode sumber.

<a name="run-a-read-only-task"></a>

### Jalankan tugas hanya-baca

[Hubungkan model Anda dan pilih ruang kerja](docs/START-HERE.md#set-up-your-workspace), lalu [jalankan satu tugas hanya-baca](docs/START-HERE.md#run-a-read-only-task) pada berkas pilihan Anda. Konfigurasi dan sesi Anda tetap tersimpan untuk eksekusi berikutnya.

<a name="inspect-and-recover"></a>

### Periksa dan pulihkan

Gunakan [panduan langkah demi langkah sesi](docs/START-HERE.md#inspect-and-recover) untuk menemukan sesi, melihat apa yang dilakukannya, dan melanjutkannya. Untuk pekerjaan yang lebih panjang, lihat [cara memeriksa tujuan persisten](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Ikuti [pengaturan CodeCompanion](docs/EDITORS.md) untuk menggunakan Harness di Neovim.

<a name="guides"></a>

<a name="operator-guides"></a>

## Panduan operator

[Semua panduan](docs/guide.md) · [Alat, persetujuan, dan pemulihan](docs/OPERATIONS.md) · [Batas pratinjau dan alur kerja yang diuji](docs/QUALIFICATION.md) · [Ekspor status eksekusi hanya-baca](docs/LIFECYCLE.md)

<a name="license"></a>

## Lisensi

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
