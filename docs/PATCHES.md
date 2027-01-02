# Локальные патчи crates.io

## Область и воспроизводимая база

Опись обновлена 2026-12-27 (Servo 0.9.0) против **архивов опубликованных крейтов**, а не Git-тегов. Подключение трёх копий: `[patch.crates-io]` в `backend/Cargo.toml`. Этот документ не меняет Rust, зависимости или CI. Проверка реализована в `scripts/supply/check-patches.mjs`, offline fixtures — в `scripts/supply/check-patches.test.mjs`.

Все файлы архивов и локальных каталогов просмотрены рекурсивно, включая скрытые, бинарные, добавленные и удалённые файлы. Нормализация сравнения: только замена байтов CRLF на LF; остальные байты, BOM, пробелы и финальный перевод строки сохраняются. Нельзя декодировать произвольные бинарные файлы как UTF-8. Режимы доступа, времена и каталоги не входят в файловую опись; символические ссылки и специальные файлы проверка отклоняет, а не молча пропускать.

Источник реестра взят из registry-записей `backend/Cargo.lock`: `registry+https://github.com/rust-lang/crates.io-index`. `https://index.crates.io/` — официальный sparse endpoint того же crates.io, не отдельный источник зависимостей. Для каждого имени прочитана запись **точной версии**; SHA-256 скачанного `.crate` совпал с её `cksum`. Адрес загрузки получен из `https://index.crates.io/config.json` (`dl`), результат — `https://static.crates.io/crates/<name>/<version>/download`. SHA-256 считается по сжатому архиву **до распаковки**, без нормализации.

**В основном lock-файле `backend/Cargo.lock` все три patched package имеют имя и версию, но НЕ имеют `source` и `checksum`.** Это path-пакеты. Нельзя приписывать этому lock-файлу контрольные суммы архивов. Основной lock фиксирует версии: winit **0.30.13** (не `.30.13`), surfman **0.14.0**, servo-paint **0.9.0**.

Для surfman дополнительный источник checksum — registry-запись `backend/patches/servo-paint/Cargo.lock`; она совпадает с индексом и архивом. Для winit и servo-paint соответствующих registry-checksum в этом вложенном lock нет: пины получены из exact-version записей индекса. Сам servo-paint во вложенном lock — корневой пакет без checksum. `Cargo.lock` из скачанного архива не является независимым доказательством собственной checksum крейта.

| Крейт | Версия | SHA-256 архива | Источник checksum кроме индекса |
|---|---|---|---|
| winit | 0.30.13 | `a6755fa58a9f8350bd1e472d4c3fcc25f824ec358933bba33306d0b63df5978d` | нет в основном и указанном вложенном lock |
| surfman | 0.14.0 | `7fe194717def845ecb64e7aeda3e2108c4b3b1584a01aa6e545e702cedca2a00` | `backend/patches/servo-paint/Cargo.lock`, registry package surfman 0.14.0 |
| servo-paint | 0.9.0 | `3064ec11d6b5f140d12acfc96b5eee186ec23a1c59b8b3c13a23df59354c11d8` | нет в основном и указанном вложенном lock |

## История, причины и подозрительные отличия

- `ef343c2` ввёл патч servo-paint-api; **патч снят при переходе на 0.9.0**: upstream 0.9.0 сам делает GL-контекст current до загрузки функций (`rendering_context.rs`, с уничтожением контекста при ошибке). Остальные отличия старой копии (замена `ref`/`ref mut`, удаление `Cargo.lock`) исправлениями не были, причина их не восстановлена, они не перенесены.
- `e95520b`: Windows-патч winit — packed signed coordinates для `WM_NCLBUTTONDOWN`, тест отрицательных координат; maximized state из HWND; синхронизация cached flags; `dragging` устанавливается при `WM_ENTERSIZEMOVE`, а не по намерению начать drag. Сброс в `WM_EXITSIZEMOVE` уже был в оригинале: это не дополнительный изменённый участок. Источники: diff, README и `RESIZE-INVESTIGATION.md`.
- `0d308f4`: servo-paint ждёт display list корневого pipeline для нового viewport и не принимает старые WebRender-кадры за готовый resize. Состояние принадлежит конкретному Painter; допуск размера ±1 px, таймаут 250 мс, добавлен модуль с тестами. `[workspace]` в его `Cargo.toml` изолирует path-крейт от workspace хоста. Источники: diff, комментарий манифеста, `RESIZE-INVESTIGATION.md`, `docs/stages/m0-results/multiwindow.md`. Это происхождение патча, **не новое подтверждение плавности resize**; расследование отмечает необходимость визуальной проверки.
- servo-paint `program_cache.rs`: программы шейдеров, собранные драйвером, хранятся в файле между запусками (`ProgramCache` WebRender, как в Firefox). Замер на Intel UHD Graphics с настоящими шейдерами первого кадра (9 штук): сборка 60 мс, при пустом кэше драйвера 417 мс, загрузка готовых 4 мс. Файл свой у каждого драйвера и его версии, с контрольной суммой; папку задаёт хост (`keep_programs_in`), без неё ничего не сохраняется. Папка должна быть недоступна страницам: её содержимое получает видеодрайвер.
- `c103929`: surfman WGL helper `SurfmanFalseWindow` больше не имеет `WS_VISIBLE`, чтобы не мигать при запуске. Но копия одновременно не содержит 44 опубликованных файла (включая metadata): workflow, gitignore и Android-пример с Gradle wrapper, ресурсами и тестами. История введения копии фиксирует их отсутствие, но не объясняет удаление: **причина не восстановлена**. Это не «только двухстрочный патч» на уровне всего архива.
- surfman `declare_surfman!` ничего не экспортирует: экспорт `NvOptimusEnablement`/`AmdPowerXpressRequestHighPerformance` отдавал окну дискретную видеокарту ноутбука. Замер на ноутбуке с NVIDIA и Intel (холодный старт, release): контекст окна 452–531 мс с флагами и 119–125 мс без них. Выбор карты оставлен системе и настройкам пользователя; при необходимости приложение может переопределить его через поле манифеста `gpu` (`window/platform/windows.rs`).
- `652f95c`: surfman X11 считал пользователей общего EGLDisplay (закрытие одного окна ломало контексты остальных, `BadDisplay` в Linux CI). **Снято при переходе на surfman 0.14.0**: соединение, созданное из чужого X11 display (`from_display_handle`, так подключаются окна), больше не владеет EGLDisplay и не вызывает Terminate (upstream-тест `test_from_x11_display`). Соединение `Connection::new` владеет собственным X11 display и своим EGLDisplay.
- `17d14c5`: в Servo-крейт добавлен текст `LICENSE-MPL`; оригинальные архивы этих файлов не содержат. Лицензия крейтов уже была MPL-2.0; это добавление текста, а не смена лицензии.
- servo-paint `.cargo-ok` (маркер распаковки Cargo, в архиве отсутствует) при переходе на 0.9.0 не перенесён.
- Servo 0.9.0: патч servo-paint перенесён трёхсторонним слиянием без конфликтов; собственного ожидания resize в upstream нет. Во время активного ожидания `FrameStart` откладывается в `ResizeGate` и восстанавливается при завершении или истечении ожидания, чтобы такт анимации не обходил ожидание нового размера; `StartedFlinging` также откладывается вместе с `FrameStart` в `ResizeGate`, чтобы касания и тики анимации не обходили ожидание resize; на границу 250 мс ставится пробуждение через `TimerRefreshDriver`.
- surfman 0.14.0: WGL helper window в upstream по-прежнему `WS_VISIBLE`, патч перенесён; 44 опубликованных файла (workflow, gitignore, Android-пример) по-прежнему не копируются.

### Диск и Git: особый случай winit Cargo.lock

В текущем worktree файл **существует на диске**, отличается от опубликованного: lock format 4 → 3, множество версий и checksum транзитивных зависимостей изменено (например ab_glyph 0.2.28 → 0.2.32). Он **не tracked**; точное правило `.gitignore` `/backend/patches/winit/Cargo.lock` добавлено в `e95520b`. История `RESIZE-INVESTIGATION.md` упоминает отдельный запуск regression test winit, но не доказывает, каким запуском создан этот lock: **причина не восстановлена**.

Решение: каноническая опись — содержимое **tracked-копии**, сравниваемое с архивом. Поэтому её `Cargo.lock` имеет статус `removed`; в `diskObservations` отдельно записан фактический статус `changed`. Чистый checkout без этого локального файла должен проходить. Checker терпит только этот точный ignored/untracked путь, отмечая его в кратком успешном выводе, но не считать его частью патча, не использовать как pin оригинального winit и не требовать текущего локального содержимого. Если файл станет tracked, это переход `removed` → `changed`/`unchanged` и проверка обязана упасть. Другие ignored/untracked файлы внутри трёх копий не разрешены автоматически.

| Крейт | Файлов в архиве | На диске | Tracked | Отличий диска / tracked от архива |
|---|---:|---:|---:|---:|
| winit | 217 | 216 | 215 | 5 / 5 (Cargo.lock имеет разные статусы) |
| surfman | 135 | 91 | 91 | 47 / 47 |
| servo-paint | 17 | 20 | 20 | 6 / 6 |

Итого 58 отличий до разрешённого исключения metadata; после исключения — 56. Неизменённых файлов в JSON нет, но проверка сравнивает **все** файлы, чтобы новые отличия не исчезали за allowlist.

## Точные исключения и JSON-опись

Единственное игнорируемое publication metadata: файл `.cargo_vcs_info.json` **в корне каждого из трёх крейтов**, без wildcard и рекурсивного исключения. Он описывает upstream Git SHA и путь публикации, не участвует в сборке; удалён у winit и surfman, сохранён без изменений у servo-paint. Ниже эти два удаления всё равно записаны как наблюдения с `ignored: true`. Upstream SHA из архивов: winit `e9809ef54b18499bb4f2cac945719ecc2a61061b`, surfman `ca64434fb50cab45d9eda38a00f01fa0ddc43fe4`, servo-paint `d3c09dcb1e33f1106af961a2bb2e9db953b1edf8` (`components/paint`). Это provenance публикации, не коммиты локальных патчей.

`Cargo.toml.orig` **не исключается**: у всех трёх копий он совпал с архивом после CRLF-нормализации; оснований скрывать будущие изменения нет. Нормализованный `Cargo.toml` тоже проверяется. Не исключаются `.cargo-ok`, `Cargo.lock` (кроме отдельно описанной disk-only обработки winit), `.github`, `.gitignore`, примеры, лицензии, бинарные ресурсы.

Пути JSON относительны `root` соответствующего крейта; это переносимые идентификаторы, не локальные абсолютные пути. `status` — отличие tracked-копии от архива; `tracked` — наличие в Git index на момент аудита. `source` фиксирует источник вывода; `reason` не выдумывает мотивацию. `normalizedSha256` у changed/added — SHA-256 локальных байтов после CRLF → LF, дополнительный pin содержимого разрешённого патча. У removed его нет.

```json
{
  "schemaVersion": 1,
  "comparison": "tracked-working-tree-vs-verified-crate",
  "normalization": "CRLF-to-LF-bytes-only",
  "ignoredPublicationMetadata": [
    ".cargo_vcs_info.json"
  ],
  "crates": [
    {
      "name": "winit",
      "version": "0.30.13",
      "root": "backend/patches/winit",
      "sha256": "a6755fa58a9f8350bd1e472d4c3fcc25f824ec358933bba33306d0b63df5978d",
      "checksumSources": [
        {
          "kind": "registry-exact-version",
          "url": "https://index.crates.io/wi/ni/winit",
          "version": "0.30.13",
          "field": "cksum"
        }
      ],
      "primaryLock": {
        "path": "backend/Cargo.lock",
        "version": "0.30.13",
        "checksum": null,
        "source": null
      },
      "archiveUrl": "https://static.crates.io/crates/winit/0.30.13/download",
      "files": [
        {
          "path": ".cargo_vcs_info.json",
          "status": "removed",
          "tracked": false,
          "source": "verified archive metadata; сравнение файлов",
          "reason": "Разрешённое исключение publication metadata; мотивация отсутствия в копии не восстановлена.",
          "ignored": true
        },
        {
          "path": "Cargo.lock",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git e95520b (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "src/platform_impl/windows/event_loop.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; git e95520b; RESIZE-INVESTIGATION.md",
          "reason": "Устанавливать dragging при WM_ENTERSIZEMOVE; сброс WM_EXITSIZEMOVE уже в оригинале.",
          "normalizedSha256": "11038b0a1855db7d123dbaf935376802003b3e807018684dc093f38be6bc1338"
        },
        {
          "path": "src/platform_impl/windows/window.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; git e95520b; RESIZE-INVESTIGATION.md",
          "reason": "Packed signed coordinates WM_NCLBUTTONDOWN, regression test; maximized из HWND; drag guard по native lifecycle.",
          "normalizedSha256": "263a3969b84239cea665b581488e43f6de645220eabe7ef5b22ff78ff00926ba"
        },
        {
          "path": "src/platform_impl/windows/window_state.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; git e95520b; RESIZE-INVESTIGATION.md",
          "reason": "Синхронизировать cached MAXIMIZED с HWND перед изменением flags.",
          "normalizedSha256": "4885b59c2a857425b5f63302f9baff6706c62d87060e194f5fd55645fb09b282"
        }
      ]
    },
    {
      "name": "surfman",
      "version": "0.14.0",
      "root": "backend/patches/surfman",
      "sha256": "7fe194717def845ecb64e7aeda3e2108c4b3b1584a01aa6e545e702cedca2a00",
      "checksumSources": [
        {
          "kind": "registry-exact-version",
          "url": "https://index.crates.io/su/rf/surfman",
          "version": "0.14.0",
          "field": "cksum"
        },
        {
          "kind": "lock",
          "path": "backend/patches/servo-paint/Cargo.lock",
          "name": "surfman",
          "version": "0.14.0",
          "source": "registry+https://github.com/rust-lang/crates.io-index",
          "field": "checksum"
        }
      ],
      "primaryLock": {
        "path": "backend/Cargo.lock",
        "version": "0.14.0",
        "checksum": null,
        "source": null
      },
      "archiveUrl": "https://static.crates.io/crates/surfman/0.14.0/download",
      "files": [
        {
          "path": ".cargo_vcs_info.json",
          "status": "removed",
          "tracked": false,
          "source": "verified archive metadata; сравнение файлов",
          "reason": "Разрешённое исключение publication metadata; мотивация отсутствия в копии не восстановлена.",
          "ignored": true
        },
        {
          "path": ".github/workflows/main.yml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": ".gitignore",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/.gitignore",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/.gitignore",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/build.gradle",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/proguard-rules.pro",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/androidTest/java/org/mozilla/surfmanthreadsexample/SurfmanInstrumentedTest.java",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/AndroidManifest.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/assets/blit.fs.glsl",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/assets/check.fs.glsl",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/assets/grid.fs.glsl",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/assets/quad.vs.glsl",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/assets/tri.fs.glsl",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/assets/tri.vs.glsl",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/java/org/mozilla/surfmanthreadsexample/MainActivity.java",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/java/org/mozilla/surfmanthreadsexample/SurfmanThreadsExampleRenderer.java",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/java/org/mozilla/surfmanthreadsexample/SurfmanThreadsExampleResourceLoader.java",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/drawable-v24/ic_launcher_foreground.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/drawable/ic_launcher_background.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/layout/activity_main.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-anydpi-v26/ic_launcher.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-anydpi-v26/ic_launcher_round.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-hdpi/ic_launcher.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-hdpi/ic_launcher_round.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-mdpi/ic_launcher.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-mdpi/ic_launcher_round.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-xhdpi/ic_launcher.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-xhdpi/ic_launcher_round.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-xxhdpi/ic_launcher.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-xxhdpi/ic_launcher_round.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/mipmap-xxxhdpi/ic_launcher_round.png",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/values/colors.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/values/strings.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/main/res/values/styles.xml",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/app/src/test/java/org/mozilla/surfmanthreadsexample/ExampleUnitTest.java",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/build.gradle",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/gradle.properties",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/gradle/wrapper/gradle-wrapper.jar",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/gradle/wrapper/gradle-wrapper.properties",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/gradlew",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/gradlew.bat",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "android-example/settings.gradle",
          "status": "removed",
          "tracked": false,
          "source": "сравнение verified crates.io archive с tracked-копией; git c103929 (первое внесение копии, не доказательство мотивации)",
          "reason": "причина не восстановлена"
        },
        {
          "path": "src/macros.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; замер ALEF_TIMING на ноутбуке с двумя видеокартами",
          "reason": "Не экспортировать флаги выбора дискретной видеокарты: её пробуждение добавляет сотни миллисекунд к старту окна.",
          "normalizedSha256": "fcde7da782aba6a603b76a199a21a0bf908d205f296018bf8dc6a0c21155f4e1"
        },
        {
          "path": "src/wgl/device.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; замер ALEF_TIMING на ноутбуке с двумя видеокартами",
          "reason": "Молчать, когда флагов выбора видеокарты нет: Alef их не экспортирует.",
          "normalizedSha256": "085375f84a1fab37790eb28b3f6752894b35f98b030a50fe926ef47bf399606b"
        },
        {
          "path": "src/wgl/context.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; git c103929",
          "reason": "Убрать WS_VISIBLE у служебного WGL окна, предотвращая мигание.",
          "normalizedSha256": "8eacc6ce55b586a0c0081b9bfa808773d7bc36215f5deec73a5fb8e7a1d8e8d9"
        }
      ]
    },
    {
      "name": "servo-paint",
      "version": "0.9.0",
      "root": "backend/patches/servo-paint",
      "sha256": "3064ec11d6b5f140d12acfc96b5eee186ec23a1c59b8b3c13a23df59354c11d8",
      "checksumSources": [
        {
          "kind": "registry-exact-version",
          "url": "https://index.crates.io/se/rv/servo-paint",
          "version": "0.9.0",
          "field": "cksum"
        }
      ],
      "primaryLock": {
        "path": "backend/Cargo.lock",
        "version": "0.9.0",
        "checksum": null,
        "source": null
      },
      "archiveUrl": "https://static.crates.io/crates/servo-paint/0.9.0/download",
      "files": [
        {
          "path": "Cargo.toml",
          "status": "changed",
          "tracked": true,
          "source": "diff; комментарий Cargo.toml; git 0d308f4",
          "reason": "Изолировать path-крейт от workspace хоста через [workspace]; postcard и возможность serialize_program крейта webrender для program_cache.",
          "normalizedSha256": "8856b9afc2b1aeabb6ae6dddd717d9592775b93c9f632db2cf915a7e84e7c3ae"
        },
        {
          "path": "LICENSE-MPL",
          "status": "added",
          "tracked": true,
          "source": "отсутствует в архиве; git 17d14c5",
          "reason": "Поставлять текст исходной лицензии MPL-2.0 рядом с patched Servo sources.",
          "normalizedSha256": "1f256ecad192880510e84ad60474eab7589218784b9a50bc7ceee34c2b91f1d5"
        },
        {
          "path": "lib.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; git 0d308f4; RESIZE-INVESTIGATION.md",
          "reason": "Подключить модули resize_wait и program_cache.",
          "normalizedSha256": "5e0a6be3eea73c26430968b104af2c0a4a1404b784307fc75e8989e602dd212d"
        },
        {
          "path": "painter.rs",
          "status": "changed",
          "tracked": true,
          "source": "diff; git 0d308f4; RESIZE-INVESTIGATION.md",
          "reason": "Ожидать root display list нового размера и не уведомлять готовность старых resize-кадров; состояние per Painter; передать WebRender сохранённые программы шейдеров.",
          "normalizedSha256": "0a5a922b81a4c9cae20f9852a4e2e54564091191b7f322d5a1fcdcffb4280f15"
        },
        {
          "path": "program_cache.rs",
          "status": "added",
          "tracked": true,
          "source": "добавленный файл; замер сборки и загрузки шейдеров WebRender",
          "reason": "Хранить собранные драйвером программы шейдеров между запусками: первый кадр не ждёт их сборки.",
          "normalizedSha256": "182dcb403cb8e7f10f64b64b1dafc350c37b94220daea30de86ea42c7fbfb38e"
        },
        {
          "path": "resize_wait.rs",
          "status": "added",
          "tracked": true,
          "source": "добавленный файл; git 0d308f4; RESIZE-INVESTIGATION.md",
          "reason": "Хелперы согласования viewport, pending frames, timeout 250 мс и тринадцать unit-тестов.",
          "normalizedSha256": "82bfd8377352194f8e10edd17e630d3ba054afaec89b32a3918517fb166ce516"
        }
      ]
    }
  ],
  "diskObservations": [
    {
      "crate": "winit",
      "path": "Cargo.lock",
      "status": "changed",
      "tracked": false,
      "ignoredByGit": true,
      "gitignoreRule": "/backend/patches/winit/Cargo.lock",
      "canonicalStatus": "removed",
      "policy": "optional-disk-only; never use for archive checksum; tracking it fails canonical status check",
      "source": "disk/archive diff; git ls-files; git check-ignore; git e95520b",
      "reason": "причина не восстановлена"
    }
  ]
}
```

## Контракт проверки

Команды из корня репозитория:

```sh
node scripts/supply/check-patches.mjs
node --test scripts/supply/check-patches.test.mjs
```

1. Прочитать единственный JSON-блок описи, проверить схему, уникальность имён и путей, допустимые статусы, точные версии и SHA-256; reject абсолютные пути и `..`. Проверить `[patch.crates-io]` и `package.name`/`package.version` локальных манифестов, отсутствие пропущенных/лишних patched crate.
2. **Обязательно** сверить все три версии с основным `backend/Cargo.lock`, даже когда `checksum` отсутствует. Отсутствие package или несовпадение версии — ошибка; отсутствие checksum в этих трёх path-записях — документированное состояние, не разрешение пропустить проверку версии.
3. Найти доступные checksum точного `(name, version, registry source)` в основном и вложенных tracked lock-файлах трёх копий. Сейчас независимые lock-пин surfman доступен в `backend/patches/servo-paint/Cargo.lock`. Любая найденная checksum должна совпасть с **пином документа**, exact-version записью индекса и скачанным архивом; нельзя выбрать удобный источник и проигнорировать конфликт. Без checksum у winit/servo-paint использовать pin документа + индекс; отсутствие lock-checksum описано выше. Не извлекать «собственную checksum» из path-package и не доверять disk-only lock winit.
4. Получить архив точной версии, проверить SHA-256 **до распаковки**. Проверить также кэш, не доверять имени файла. Распаковать в новую временную директорию с проверкой tar entries: единственный ожидаемый префикс `<name>-<version>/`, отсутствие traversal, абсолютных имён, ссылок, специальных файлов и дубликатов. Не распаковывать в репозиторий.
5. Сравнить объединение всех путей оригинала и tracked-копии, читая текущие bytes tracked-файлов с диска (не старые blobs HEAD). Tracked, но отсутствующий на диске файл — ошибка. Отдельно проверить дерево диска на непредусмотренные untracked/ignored добавления; listed changed/added передать сравнению статуса, равенства Git tracking полю `tracked` и content pin, чтобы корректные bytes без Git tracking дали именованный `tracking mismatch`. Применить только точные исключения выше.
6. Проверять равенство множеств **`(crate, path, status)`**, не только имён. `changed` требует наличия обоих файлов и различия; `added` — отсутствия в архиве и наличия локально; `removed` — наличия в архиве и отсутствия в tracked-копии. Удаление listed changed, восстановление removed, удаление added, возврат changed к оригиналу и любой переход статуса обязаны завершаться ошибкой. Сверить `normalizedSha256` changed/added: allowlist путей не разрешает произвольную новую правку в уже изменённом файле.
7. Exit **0** — проверка выполнена, совпала и временная распаковка удалена; **1** — несовпадение pin/версии/статуса/содержимого, неправильная опись, unsafe archive, неожиданный файл или отсутствующий обязательный документ/манифест/lock (ENOENT с точным repo-relative путём); **2** — проверку невозможно завершить из-за сети, timeout, недоступного/непригодного временного кэша, другого файлового I/O или отсутствующего распаковщика. Ошибка удаления временной распаковки сообщает `patches: temporary cleanup failed`: после успешной проверки даёт exit 2 без вывода OK, после неуспешной сохраняет исходный exit 1/2. Exit 2 не считать успехом или пропуском CI. Полученный архив с неверной checksum — exit 1, а не «сеть недоступна».

Offline-тесты без Rust/cargo: CRLF/LF-equivalence и бинарные байты; новая changed/added/removed разница; все переходы статусов (особенно удаление listed changed); изменение содержимого уже разрешённого changed/added; конфликт doc/index/lock checksum; отсутствие primary package и неверная primary version при отсутствии checksum; оба состояния disk-only winit lock и попытка сделать его tracked; hidden files, строгий ignore metadata и проверяемый Cargo.toml.orig; poisoned cache; archive traversal/links; сеть/cache failure и другой I/O с exit 2; удаление обязательных docs/манифестов/locks с exit 1 и точным относительным именем; успешный/неуспешный cleanup после exit 0/1/2; точные cold/warm/refetched counts. Fixtures и мутации только в OS temp, не в исходных копиях.

## Архивы, временный кэш и обслуживание

Checker использует только Node.js built-ins и внешние read-only Git и tar. Перед распаковкой gzip ограничен 256 MiB; проверяются сырые tar headers, checksum заголовка, безопасные имена, ожидаемый префикс, уникальность, типы regular/directory и нулевой конец архива. Links, special files, PAX и GNU link extensions отвергаются; GNU long-name headers разрешены только с последующим безопасным regular/directory entry (нужны реальному surfman архиву): это ограниченный контракт для этих опубликованных архивов, не универсальный tar reader. Распаковка через stdin `tar -xzf -` с временным `cwd` обходит Windows drive-colon. Git/tar spawn ограничен 20 с; fetch вместе с чтением body — 15 с, ответ — 64 MiB. Все diagnostics используют переносимые repo-relative идентификаторы или общие сообщения, без приватных абсолютных путей.

Кэш по умолчанию `os.tmpdir()/alef-patches-cache-v1`: ключ name/version/doc SHA-256, отдельные `.json` exact-version registry record и `.crate`. Атомарная запись через уникальный временный файл; на каждом чтении сверяются имя/версия/cksum record и hash архива. Warm cache не обращается к свежему индексу. Успешный вывод после cleanup содержит число крейтов из проверенного кэша (`N verified cache`) и число загруженных заново (`M fetched`); сумма равна числу проверенных крейтов. Cold/повреждённый кэш требует свежей exact-version записи индекса и архива: универсального утверждения «no fresh index» нет. Повреждённый кэш перезагружается; при недоступной сети — exit 2, неверная полученная checksum — exit 1. Новые extraction-директории удаляются в finally; verified cache сохраняется. Кэш Cargo, репозиторий и patches не заполняются. Export helpers и async `main({root, cache, fetch, git, stdout, stderr, cleanup})` позволяют offline fixtures с synthetic tar, fake fetch и fake Git state; реальный CLI всегда читает Git index. TOML читается ограниченно: generated Cargo.lock package string fields и существующие простые manifest sections/path entries, не полный TOML parser.

### winit

Summary: Windows signed drag coordinates, native maximized flags и lifecycle dragging; upstream 0.30.13. Rebase: перенести только три Windows source diff; проверить native события и отрицательные координаты; повторно решить удаление upstream Cargo.lock. Disk-only ignored lock не переносить в patch и не использовать как checksum.

### surfman

Summary: невидимое WGL helper window (`src/wgl/context.rs`), отключение экспорта флагов дискретной видеокарты в `src/macros.rs` и тишина при их отсутствии в `src/wgl/device.rs`; upstream 0.14.0. Rebase: проверить, появился ли fix в upstream, и перенести все три правки (`wgl/context.rs`, `macros.rs`, `wgl/device.rs`), если нет; пересмотреть удалённые Android/workflow файлы, не считать их автоматически необходимыми удалениями; сверить nested lock pin. При обновлении перепроверить, что X11-соединения из display handle не терминируют общий EGLDisplay.

### servo-paint

Summary: per-Painter resize wait, root display list, timeout 250 мс, файл программ шейдеров, workspace isolation и текст MPL; upstream 0.9.0. Rebase: согласовать Painter API с upstream, перенести resize_wait, program_cache и подключения, отдельно проверить resize визуально; пересмотреть workspace и лицензионные добавления, обновить nested lock pins.

### Общий порядок обновления

При обновлении upstream или патча: отдельно согласовать версии; получить новый точный архив и checksum из реестра; проверить имеющиеся lock-пины; сравнить всё дерево без расширения исключений; пересмотреть каждое added/removed и каждую причину; обновить JSON, content pins и сведения о provenance одновременно с изменением копии. Не менять checksum ради прохождения проверки и не делать автообновление описи самим checker. Для неизвестной мотивации оставлять «причина не восстановлена», а не ссылаться на ненайденный коммит. Визуальные/платформенные тесты эффективности патчей — отдельный gate: эта проверка доказывает происхождение и отсутствие неучтённых изменений, не корректность рендеринга.
