//! Платформенные пути macOS: определение .app bundle и пользовательские
//! каталоги (Documents / Application Support) через системные API.
//!
//! До bundle-этапа приложение было «портативным»: все ресурсы и настройки
//! искались/писались рядом с exe. Для автономного
//! `PocketTTS-GUI-Rust.app` это недопустимо:
//! - bundle может лежать в /Applications — запись внутрь запрещена;
//! - реальные каталоги пользователя могут быть перенаправлены
//!   (iCloud Desktop&Documents, сменённый домашний каталог), поэтому
//!   `~/Documents` нельзя собирать конкатенацией строк — используется
//!   `NSSearchPathForDirectoriesInDomains` (Foundation);
//! - ресурсы (модели/ORT/ffmpeg) лежат в канонических местах bundle:
//!   `Contents/Resources`, `Contents/Frameworks`, `Contents/MacOS`.
//!
//! Разработческий запуск (`target/release/...`) bundle-логикой не
//! затрагивается: определение bundle — строгое совпадение структуры
//! `<X>.app/Contents/MacOS/<exe>`, у dev-бинарника её нет.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Имя каталога приложения в Application Support / Documents.
pub const APP_DIR_NAME: &str = "PocketTTS-GUI-Rust";

/// `Contents`-каталог bundle для переданного пути exe (или None).
/// Отдельная функция (а не только current_exe-кэш) — для ресурсов/тестов.
pub fn bundle_contents_from_exe(exe: &Path) -> Option<PathBuf> {
    bundle_contents_from_macos_dir(exe.parent()?)
}

/// `Contents`-каталог bundle, если `dir` — это `<X>.app/Contents/MacOS`.
/// ВАЖНО: принимает КАТАЛОГ (например, каталог exe), а не путь бинарника.
pub fn bundle_contents_from_macos_dir(dir: &Path) -> Option<PathBuf> {
    if dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents = dir.parent()?;
    if contents.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app = contents.parent()?;
    if !app.file_name()?.to_str()?.ends_with(".app") {
        return None;
    }
    Some(contents.to_path_buf())
}

/// `Contents`-каталог bundle или None (обычный dev-запуск).
pub fn app_bundle_contents_dir() -> Option<PathBuf> {
    static CACHE: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| bundle_contents_from_exe(&exe))
        })
        .clone()
}

/// Приложение запущено из .app bundle (Finder/`open`/прямой запуск
/// бинарника из Contents/MacOS — одно и то же расположение).
pub fn is_app_bundle() -> bool {
    app_bundle_contents_dir().is_some()
}

// ============ пользовательские каталоги macOS ============

#[cfg(target_os = "macos")]
mod user_dirs {
    //! Поиск пользовательских каталогов через Foundation:
    //! `NSSearchPathForDirectoriesInDomains` возвращает реальные пути с
    //! учтённым перенаправлением папок (в отличие от конкатенации $HOME).
    //!
    //! ВАЖНО (управление памятью): функция возвращает AUTORELEASED-массив
    //! (правило: owned-ссылку дают только Create/Copy-функции). Поэтому
    //! массив НЕ освобождается вручную, а вызов оборачивается собственным
    //! autorelease pool (objc_autoreleasePoolPush/Pop): объекты корректно
    //! освобождаются сразу, а не при завершении потока, и вызов безопасен
    //! на любом потоке (тесты, воркеры) — без over-release и утечек.
    use std::ffi::c_void;
    use std::path::PathBuf;

    // NSSearchPathDirectory: NSDocumentDirectory=9,
    // NSApplicationSupportDirectory=14; маска NSUserDomainMask=1.
    pub const NS_DOCUMENT_DIRECTORY: u64 = 9;
    pub const NS_APPLICATION_SUPPORT_DIRECTORY: u64 = 14;
    const NS_USER_DOMAIN_MASK: u64 = 1;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "Foundation", kind = "framework")]
    extern "C" {
        fn NSSearchPathForDirectoriesInDomains(
            directory: u64,
            domain_mask: u64,
            expand_tilde: bool,
        ) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
        fn CFStringGetLength(s: *const c_void) -> isize;
        fn CFStringGetCString(
            s: *const c_void,
            buffer: *mut std::ffi::c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> bool;
    }

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    /// Первый путь домена пользователя для каталога `dir` (UTF-8).
    fn search(dir: u64) -> Option<PathBuf> {
        // SAFETY: autorelease pool — push/pop на одном потоке; все
        // полученные объекты (массив, строки) живут до pop и копируются
        // в буфер до освобождения.
        let pool = unsafe { objc_autoreleasePoolPush() };
        let out = search_inner(dir);
        unsafe { objc_autoreleasePoolPop(pool) };
        out
    }

    fn search_inner(dir: u64) -> Option<PathBuf> {
        // SAFETY: чистая функция запроса путей; массив autorelease'ится
        // нашим пулом (вручную НЕ освобождаем — не Create/Copy).
        let arr = unsafe { NSSearchPathForDirectoriesInDomains(dir, NS_USER_DOMAIN_MASK, true) };
        if arr.is_null() {
            return None;
        }
        // SAFETY: индекс проверен против CFArrayGetCount; строки принадлежат
        // массиву, копируются в буфер до возврата из функции.
        unsafe {
            let count = CFArrayGetCount(arr);
            if count <= 0 {
                return None;
            }
            let s = CFArrayGetValueAtIndex(arr, 0);
            if s.is_null() {
                return None;
            }
            // буфер: UTF-8 вплоть до 4 байт на символ + NUL
            let len = CFStringGetLength(s);
            let cap = len.saturating_mul(4).saturating_add(1);
            let mut buf = vec![0u8; cap as usize];
            if !CFStringGetCString(s, buf.as_mut_ptr().cast(), cap, K_CF_STRING_ENCODING_UTF8) {
                return None;
            }
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let path = std::str::from_utf8(&buf[..end]).ok()?;
            Some(PathBuf::from(path))
        }
    }

    pub fn documents_dir() -> Option<PathBuf> {
        search(NS_DOCUMENT_DIRECTORY)
    }

    pub fn application_support_dir() -> Option<PathBuf> {
        search(NS_APPLICATION_SUPPORT_DIRECTORY)
    }
}

#[cfg(target_os = "macos")]
use user_dirs as sys_dirs;

#[cfg(not(target_os = "macos"))]
mod user_dirs {
    use std::path::PathBuf;
    pub fn documents_dir() -> Option<PathBuf> {
        home().map(|h| h.join("Documents"))
    }
    pub fn application_support_dir() -> Option<PathBuf> {
        home().map(|h| h.join(".local").join("share"))
    }
    fn home() -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}
#[cfg(not(target_os = "macos"))]
use user_dirs as sys_dirs;

/// Реальный домашний каталог (fallback, если системный поиск недоступен).
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Каталог Documents пользователя (перенаправление папок учтено).
/// Fallback при недоступности системного API — `$HOME/Documents`.
pub fn documents_dir() -> Option<PathBuf> {
    sys_dirs::documents_dir().or_else(|| home_dir().map(|h| h.join("Documents")))
}

/// `~/Library/Application Support` (каталог ОС, без имени приложения).
pub fn application_support_base_dir() -> Option<PathBuf> {
    sys_dirs::application_support_dir()
        .or_else(|| home_dir().map(|h| h.join("Library").join("Application Support")))
}

/// Каталог настроек приложения:
/// `~/Library/Application Support/PocketTTS-GUI-Rust`.
/// Создаётся при первом обращении (create_dir_all только собственного
/// листа — политика SAFETY_AUDIT: никаких удалений, только создание).
pub fn app_support_dir() -> Option<PathBuf> {
    let dir = application_support_base_dir()?.join(APP_DIR_NAME);
    if !dir.is_dir() {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!(
                "примечание: не удалось создать каталог настроек {}: {e}",
                dir.display()
            );
            return None;
        }
    }
    Some(dir)
}

/// Каталог результатов по умолчанию для bundle-режима:
/// `~/Documents/PocketTTS-GUI-Rust/Output`. Сам каталог создаётся
/// конвейером при запуске задания (безопасное создание без следования по
/// ссылкам), здесь только путь.
pub fn default_output_dir() -> Option<PathBuf> {
    documents_dir().map(|d| d.join(APP_DIR_NAME).join("Output"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let d = std::env::temp_dir().join(format!(
            "pockettts_plat_{}_{}_{}",
            std::process::id(),
            tag,
            nanos
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Строгая структура bundle: только `<X>.app/Contents/MacOS/<exe>`
    /// распознаётся; остальные расположения — не bundle.
    #[test]
    fn bundle_detection_structural() {
        let base = tmpdir("bundle");
        let exe = base
            .join("My.app")
            .join("Contents")
            .join("MacOS")
            .join("app");
        assert_eq!(
            bundle_contents_from_exe(&exe),
            Some(base.join("My.app").join("Contents"))
        );
        // путь с пробелами/кириллицей — обычный кейс дистрибутива
        let cyr = base
            .join("Тест папка.app")
            .join("Contents")
            .join("MacOS")
            .join("a");
        assert!(bundle_contents_from_exe(&cyr).is_some());
        // не bundle: exe в MacOS без Contents; `Contents` без `.app`;
        // произвольный подкаталог; `.app` без Contents/MacOS
        assert!(bundle_contents_from_exe(&base.join("MacOS").join("a")).is_none());
        assert!(bundle_contents_from_exe(
            &base
                .join("X.notapp")
                .join("Contents")
                .join("MacOS")
                .join("a")
        )
        .is_none());
        assert!(bundle_contents_from_exe(&base.join("X.app").join("MacOS").join("a")).is_none());
        assert!(bundle_contents_from_exe(&base.join("x")).is_none());
        assert!(bundle_contents_from_exe(Path::new("a")).is_none());
    }

    /// Семантика аргументов (ловушка, найденная в bundle-сборке):
    /// `bundle_contents_from_exe` ждёт ПУТЬ БИНАРНИКА, а
    /// `bundle_contents_from_macos_dir` — КАТАЛОГ. Передача каталога в
    /// exe-функцию обязана давать None (молчаливый ложный негатив — баг).
    #[test]
    fn exe_vs_dir_argument_semantics() {
        let base = tmpdir("sem");
        let app = base.join("A.app");
        let exe = app.join("Contents").join("MacOS").join("bin");
        let macos = app.join("Contents").join("MacOS");
        assert_eq!(bundle_contents_from_exe(&exe), Some(app.join("Contents")));
        assert_eq!(
            bundle_contents_from_macos_dir(&macos),
            Some(app.join("Contents"))
        );
        assert_eq!(
            bundle_contents_from_exe(&macos),
            None,
            "каталог не является путём бинарника"
        );
        assert_eq!(
            bundle_contents_from_macos_dir(&exe),
            None,
            "путь бинарника не является каталогом MacOS"
        );
    }

    /// dev-запуск (target/release или тестовый харнесс) — не bundle:
    /// current_exe тестового харнесса структурно не совпадает с
    /// `<X>.app/Contents/MacOS/…`.
    #[test]
    fn dev_run_is_not_bundle() {
        assert!(!is_app_bundle());
    }

    /// Каталоги пользователя существуют и абсолютны (macOS-машина
    /// разработчика; на CI без HOME тест просто пропускается).
    #[test]
    fn user_dirs_sane_when_home_present() {
        if home_dir().is_none() {
            return;
        }
        let docs = documents_dir().expect("documents_dir");
        assert!(docs.is_absolute(), "{}", docs.display());
        let appsup = application_support_base_dir().expect("application_support_base_dir");
        assert!(appsup.is_absolute(), "{}", appsup.display());
        let out = default_output_dir().expect("default_output_dir");
        assert!(out.ends_with("Output"), "{}", out.display());
        assert!(out.starts_with(&docs), "{}", out.display());
    }
}
