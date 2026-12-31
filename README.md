# DBIBackend for macOS

Нативный macOS-клиент для **DBI** (`Install title from DBIbackend`) по USB, написанный на **Rust** (`eframe`/`egui` + `rusb`/`libusb`), без Python и Tkinter.

A native macOS USB backend GUI for Nintendo Switch **DBI**, written in Rust.

## Возможности
- Поддержка `.nsp`, `.nsz`, `.xci`, `.xcz` (отдельные файлы и рекурсивное добавление папок).
- Drag-and-drop в окно приложения и передача путей через аргументы командной строки:
  ```bash
  open -na /Applications/DBIBackend.app --args /path/to/game.nsp /path/to/folder
  ```
- Ограничение размера bulk-записи до `64 KiB` (`0x10000`) для стабильной работы с `IOUSBHostPipe` на macOS и буферизация чанков по `1 MiB` (`0x100000`).
- Отображение статуса подключения, скорости передачи (`МБ/с`), текущего файла и живого лога.

## Сборка и установка

Требования: Rust (`cargo`) и `libusb`:

```bash
brew install libusb pkg-config
make app
make install
```

Запуск напрямую из исходников:

```bash
cargo run --release -- /path/to/game.nsp
```

## Использование со Switch
1. Запустите `DBIBackend.app` и добавьте `.nsp`/`.nsz`/`.xci` (или передайте через `--args`).
2. Нажмите **«Запустить сервер»**.
3. Подключите Switch по USB и откройте в **DBI → `Install title from DBIbackend`**.
