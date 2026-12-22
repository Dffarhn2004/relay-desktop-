# Rencana Relay: dari "jalan" menjadi "dipakai tiap hari"

Kondisi dasar: cabang `fix/review-fixes`, commit `18e8185`. Empat commit sesudah `20e8611` (perbaikan review, folder build/dist/target, design task lewat provider dengan FigCraft MCP, zoom dan font) belum saya uji.

## Tujuan

Satu alur harian yang bisa dipercaya:

1. Buka proyek.
2. Lihat provider sudah login.
3. Tulis tugas.
4. Setujui aksi agent.
5. Periksa diff.
6. Selesai, dan riwayatnya masih ada besok.

Fitur yang tidak membantu alur ini dikerjakan belakangan atau disembunyikan.

Catatan penting: sesi Claude, Codex, atau Cursor sungguhan **belum pernah diuji** dari Relay. Itu risiko terbesar, lebih besar daripada tampilan. Karena itu urutannya: buktikan alurnya, baru poles.

## Fase 1. Buktikan alur inti

| # | Tugas | Selesai kalau |
|---|---|---|
| 1.1 | Build debug dari cabang ini, jalankan `cargo test` dan `tsc -b` | Keduanya lulus, app terbuka |
| 1.2 | Perbaiki CLI Codex (`npm install -g @openai/codex`) dan login ketiga provider | Badge tiap provider sesuai kenyataan |
| 1.3 | Claude: Ask, lalu Agent mengubah satu file di proyek contoh | Izin muncul, file berubah, diff terlihat, riwayat tetap ada setelah restart |
| 1.4 | Ulangi 1.3 untuk Codex dan Cursor | Sama. Yang gagal dicatat beserta pesan error aslinya |
| 1.5 | Coba batal di tengah run, tolak izin, matikan internet | App tidak macet, pesan error bisa dimengerti |
| 1.6 | Agent mencoba membaca `.env` | Ditolak |

Jangan mulai Fase 2 sebelum 1.3 lulus. Pakai proyek contoh, bukan proyek kerja, sampai 1.6 lulus.

## Fase 2. Bersihkan UI (checklist unslop)

Sumber aturan: [unslop-ui](https://github.com/felipebasurto/unslop-ui) (MIT, teks dan dekorasi) dan [unslop-design-skill](https://github.com/m0rphMZ/unslop-design-skill) (MIT, hierarki dan craft).

### Temuan di kode

| Layar | Tingkat | Masalah | Perbaikan |
|---|---|---|---|
| Header chat | Berat | Label kecil kapital + judul + paragraf + status, sebelum ada isi apa pun | Sisakan satu baris: nama proyek, status provider, tombol Stop. Hapus label dan paragraf |
| Design | Berat | Dua header bertumpuk ("Design with FigCraft" dan "Shape the interface"), status FigCraft muncul di beberapa tempat | Satu header, satu status FigCraft |
| Layar awal | Sedang | Slogan "A calmer place to build with agents." dan label "PERSONAL AGENT WORKSPACE" | "Open a project" dan satu tombol |
| Dialog (Settings, Memory, Approval, Edit) | Sedang | Label kapital di atas judul | Hapus, judul saja |
| Antrean | Ringan | "Review the sequence before you run it." | Hapus |
| Titlebar | Sedang | Indikator bergambar cabang git bertuliskan "local project", bukan data nyata | Tampilkan nama cabang asli atau hapus |
| Status dot (6 tempat) | Sedang | Titik status juga dipakai saat tidak ada status hidup | Titik hanya untuk connected/running/error |
| `styles.css` | Berat | Sekitar 300 warna hex berbeda | Jadikan token: 3 permukaan, 3 teks, 2 garis, 1 aksen, 3 status |

### Urutan kerja

1. **Teks dan dekorasi** (U1, U3, U4, U6, U10). Tanpa mengubah logika atau layout.
2. **Satu aksi utama per layar.** Sekarang composer punya "Stack prompt", "Stack + reviews", dan "Send now" berjajar. Utamakan Send/Run, sisanya masuk menu kecil.
3. **Token warna dan jarak** (4/8/12/16/24/32). Skala font sudah ada.
4. **Kontras dan fokus keyboard** (teks 4.5:1, fokus terlihat).
5. **Keadaan kosong, loading, error** untuk chat, antrean, dan Design.

Selesai kalau: tiap layar cuma punya satu tombol biru, tidak ada paragraf penjelas yang bisa dihapus tanpa rugi, dan kamu bisa menjelaskan fungsi tiap layar setelah melihat 3 detik.

Cara memeriksa: screenshot sebelum dan sesudah untuk tiap mode, pada zoom 100% dan lebar jendela minimum.

### Mode diringkas (disetujui pemilik, sudah diubah di kode, belum dilihat di app)

Tiga mode: **Chat** (Alt+1), **Code** (Alt+2, dulu Hybrid), **Design** (Alt+3). Mode IDE dihapus. Pengaturan lama yang tersimpan sebagai `ide` otomatis dibuka sebagai Code.

## Fase 3. Design mode bolak-balik

| # | Tugas | Selesai kalau |
|---|---|---|
| 3.1 | Uji task design lewat provider dengan FigCraft MCP (commit `87c4d31`) | Satu klik Approve menghasilkan file di folder `design` dan preview tampil |
| 3.2 | Periksa izin tool FigCraft dari sisi provider | Tool yang menulis atau membuka file meminta izin, tidak disetujui diam-diam |
| 3.3 | Handoff ke implementasi | Task implementasi membaca hasil design dan mengubah kode |
| 3.4 | Error FigCraft mati di tengah jalan | Pesan jelas, bisa diulang |

## Fase 4. Siap dipakai

| # | Tugas | Selesai kalau |
|---|---|---|
| 4.1 | Installer MSI/NSIS dari CI, pasang di komputer | Terpasang, ikon benar, data tetap ada setelah update |
| 4.2 | Ganti proyek, urutkan antrean, simpan file yang diubah di luar app | Tidak ada data hilang |
| 4.3 | LSP (sudah diputuskan masuk rilis pertama, R-09) | Diagnostik dan go-to-definition di TS dan Rust |
| 4.4 | Perbarui `README.md` | Status dan cara pasang sesuai kenyataan |

## Fase 5. Pakai sendiri seminggu

Pakai Relay untuk tugas nyata. Tiap kali kamu pindah ke Cursor atau terminal lain, catat alasannya dalam satu baris. Daftar itu yang jadi backlog berikutnya, bukan daftar ide.

## Aturan kerja untuk coding AI

- Satu fase satu cabang. Jangan commit langsung ke `main`.
- Sebuah tugas selesai hanya kalau kolom "Selesai kalau" sudah dicoba di app. Kalau cuma lulus compile, tulis "belum diuji".
- Jangan menambah fitur atau teks penjelas di luar tugas.
- Jangan mengirim data proyek nyata ke provider saat pengujian.

## Prompt siap tempel ke Cursor

Fase 1:

> Baca PLAN.md. Kerjakan Fase 1 saja, urut dari 1.1. Berhenti di tugas yang gagal, laporkan error aslinya, perbaiki, ulangi. Jangan ubah tampilan.

Fase 2:

> Baca PLAN.md Fase 2. Terapkan urutan kerja langkah 1 saja (teks dan dekorasi). Tunjukkan daftar sebelum → sesudah, lalu tunggu persetujuan sebelum langkah 2.
