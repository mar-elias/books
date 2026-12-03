use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{Manager, State};

use crate::db::{self, Book, BookList, BookScope, Draft, Library};
use crate::metadata::{self, BookFormat};

pub struct AppState {
    pub library: Mutex<Result<Library, String>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ScopeQuery {
    All,
    Author { author: String },
    Category { name: String },
    Tag { name: String },
    List { id: i64 },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookForm {
    pub title: String,
    pub author: String,
    pub year: String,
    pub folder_path: String,
    pub pdf_path: String,
    pub epub_path: String,
    pub cover_path: String,
    pub categories: String,
    pub tags: String,
    pub color: String,
    pub notes: String,
    pub notes_path: String,
    pub rating: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BookCard {
    #[serde(flatten)]
    book: Book,
    author_label: String,
    format_label: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorRow {
    author: String,
    label: String,
    count: i64,
}

fn with_library<T>(
    state: &AppState,
    f: impl FnOnce(&Library) -> Result<T, String>,
) -> Result<T, String> {
    let guard = state.library.lock().map_err(|err| err.to_string())?;
    match &*guard {
        Ok(library) => f(library),
        Err(err) => Err(err.clone()),
    }
}

fn parse_year(value: &str) -> Result<Option<i32>, String> {
    let value = value.trim();
    if value.is_empty() {
        Ok(None)
    } else {
        value
            .parse::<i32>()
            .map(Some)
            .map_err(|_| "Year should be a number.".to_string())
    }
}

pub fn form_to_draft(form: BookForm, keep_cover: Option<Vec<u8>>) -> Result<Draft, String> {
    let year = parse_year(&form.year)?;
    let folder_path = existing_folder(&form.folder_path)?;
    let (pdf_path, pdf_file) = existing_book_file(
        &folder_path,
        &form.pdf_path,
        BookFormat::Pdf,
        "PDF book path",
        "PDF book path should be a PDF file.",
        "That PDF file is missing.",
    )?;
    let (epub_path, epub_file) = existing_book_file(
        &folder_path,
        &form.epub_path,
        BookFormat::Epub,
        "EPUB book path",
        "EPUB book path should be an EPUB file.",
        "That EPUB file is missing.",
    )?;
    let format = if !pdf_path.is_empty() {
        BookFormat::Pdf.as_str().to_string()
    } else if !epub_path.is_empty() {
        BookFormat::Epub.as_str().to_string()
    } else {
        String::new()
    };
    let title = {
        let text = form.title.trim();
        if !text.is_empty() {
            text.to_string()
        } else if let Some(stem) = file_stem(&pdf_path).or_else(|| file_stem(&epub_path)) {
            stem
        } else {
            "Untitled".to_string()
        }
    };
    let author = form.author.trim().to_string();
    let color = parse_color(&form.color)?;
    let notes = form.notes.trim().to_string();
    let notes_path = notes_file(&folder_path, &form.notes_path)?;
    let rating = parse_rating(&form.rating)?;
    let (_, cover_file) = relative_file(&folder_path, &form.cover_path, "Cover path")?;
    let cover = cover_bytes(
        cover_file.as_deref(),
        pdf_file.as_deref(),
        epub_file.as_deref(),
        &title,
        &author,
        keep_cover,
    )?;
    Ok(Draft {
        title,
        author,
        year,
        folder_path,
        pdf_path,
        epub_path,
        format,
        categories: db::split_names(&form.categories),
        tags: db::split_names(&form.tags),
        cover_png: cover,
        color,
        notes,
        notes_path,
        rating,
    })
}

fn file_stem(path: &str) -> Option<String> {
    Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
}

fn existing_folder(value: &str) -> Result<String, String> {
    let text = value.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let path = PathBuf::from(text);
    if path.is_dir() {
        Ok(path.to_string_lossy().into_owned())
    } else if path.exists() {
        Err("Book folder path should be a folder.".to_string())
    } else {
        Err("That folder is missing.".to_string())
    }
}

fn existing_book_file(
    folder: &str,
    value: &str,
    format: BookFormat,
    label: &str,
    wrong: &str,
    missing: &str,
) -> Result<(String, Option<PathBuf>), String> {
    let text = value.trim();
    if text.is_empty() {
        return Ok((String::new(), None));
    }
    if BookFormat::from_path(Path::new(text)) != Some(format) {
        return Err(wrong.to_string());
    }
    let (relative, full) = relative_file(folder, text, label)?;
    let Some(full) = full else {
        return Ok((String::new(), None));
    };
    if !full.is_file() {
        return Err(missing.to_string());
    }
    Ok((relative, Some(full)))
}

fn notes_file(folder: &str, value: &str) -> Result<String, String> {
    let (relative, full) = relative_file(folder, value, "Notes path")?;
    if let Some(full) = full {
        if !full.is_file() {
            return Err("That notes file is missing.".to_string());
        }
    }
    Ok(relative)
}

fn relative_file(folder: &str, value: &str, label: &str) -> Result<(String, Option<PathBuf>), String> {
    let text = value.trim();
    if text.is_empty() {
        return Ok((String::new(), None));
    }
    let folder = folder.trim();
    if folder.is_empty() {
        return Err(format!("Set a book folder before the {label}."));
    }
    let input = Path::new(text);
    let relative = if input.is_absolute() {
        input.strip_prefix(folder).map_err(|_| {
            format!("{label} should be relative to the book folder.")
        })?
    } else {
        input
    };
    if relative.components().any(|component| {
        matches!(component, Component::ParentDir | Component::RootDir)
    }) {
        return Err(format!("{label} should stay inside the book folder."));
    }
    let stored: PathBuf = relative
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    if stored.as_os_str().is_empty() {
        return Err(format!("{label} should be relative to the book folder."));
    }
    let relative = stored.to_string_lossy().into_owned();
    let full = PathBuf::from(folder).join(stored);
    Ok((relative, Some(full)))
}

fn parse_rating(value: &str) -> Result<Option<i32>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    match value.parse::<i32>() {
        Ok(score) if (0..=5).contains(&score) => Ok(Some(score)),
        _ => Err("Rating should be from 0 to 5.".to_string()),
    }
}

const BOOK_COLORS: &[&str] = &[
    "#f9c650",
    "#ff8a00",
    "#fa517e",
    "#71c15d",
    "#5ea7ef",
    "#c17ad5",
    "#fce94f",
];

fn parse_color(value: &str) -> Result<String, String> {
    let text = value.trim().trim_start_matches('#').to_ascii_lowercase();
    if text.is_empty() {
        return Ok(String::new());
    }
    let rgb = if text.len() == 8 && text.starts_with("ff") {
        &text[2..]
    } else {
        text.as_str()
    };
    let color = format!("#{rgb}");
    if BOOK_COLORS.contains(&color.as_str()) {
        Ok(color)
    } else {
        Err("Choose one of the colors.".to_string())
    }
}

fn cover_bytes(
    cover_path: Option<&Path>,
    pdf_path: Option<&Path>,
    epub_path: Option<&Path>,
    title: &str,
    author: &str,
    keep_cover: Option<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    if let Some(cover_path) = cover_path {
        let bytes = std::fs::read(cover_path).map_err(|_| "Could not read that cover.".to_string())?;
        return metadata::png_from_bytes(&bytes)
            .map_err(|_| "Could not read that cover.".to_string());
    }
    if let Some(bytes) = keep_cover.filter(|bytes| bytes.starts_with(b"\x89PNG")) {
        return Ok(bytes);
    }
    if let Some(bytes) = cover_from_book(pdf_path).or_else(|| cover_from_book(epub_path)) {
        return Ok(bytes);
    }
    if pdf_path.is_none() && epub_path.is_none() {
        return metadata::title_card_png(title, author).map_err(|err| err.to_string());
    }
    Err("Could not read a cover from that book.".to_string())
}

fn cover_from_book(path: Option<&Path>) -> Option<Vec<u8>> {
    metadata::extract(path?)
        .ok()
        .map(|extracted| extracted.cover_png)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryPaths {
    pub database_path: String,
    pub covers_path: String,
}

#[tauri::command]
pub fn library_paths() -> LibraryPaths {
    LibraryPaths {
        database_path: db::database_path().to_string_lossy().into_owned(),
        covers_path: db::covers_dir().to_string_lossy().into_owned(),
    }
}

#[tauri::command]
pub fn books(state: State<AppState>, scope: ScopeQuery) -> Result<Vec<BookCard>, String> {
    let scope = match scope {
        ScopeQuery::All => BookScope::All,
        ScopeQuery::Author { author } => BookScope::Author(author),
        ScopeQuery::Category { name } => BookScope::Category(name),
        ScopeQuery::Tag { name } => BookScope::Tag(name),
        ScopeQuery::List { id } => BookScope::List(id),
    };
    with_library(&state, |library| {
        library
            .books(&scope)
            .map_err(|err| err.to_string())
            .map(|books| books.into_iter().map(book_card).collect())
    })
}

#[tauri::command]
pub fn authors(state: State<AppState>) -> Result<Vec<AuthorRow>, String> {
    with_library(&state, |library| {
        library.authors().map_err(|err| err.to_string()).map(|groups| {
            groups
                .into_iter()
                .map(|group| AuthorRow {
                    label: db::author_label(&group.author),
                    author: group.author,
                    count: group.count,
                })
                .collect()
        })
    })
}

fn book_card(book: Book) -> BookCard {
    let format_label = match book.format.as_str() {
        "epub" => BookFormat::Epub.label().to_string(),
        "pdf" => BookFormat::Pdf.label().to_string(),
        _ => String::new(),
    };
    let author_label = db::author_label(&book.author);
    BookCard {
        book,
        author_label,
        format_label,
    }
}

#[tauri::command]
pub fn categories(state: State<AppState>) -> Result<Vec<db::NameCount>, String> {
    with_library(&state, |library| {
        library.categories().map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn tags(state: State<AppState>) -> Result<Vec<db::NameCount>, String> {
    with_library(&state, |library| {
        library.tags().map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn lists(state: State<AppState>) -> Result<Vec<BookList>, String> {
    with_library(&state, |library| {
        library.lists().map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn shelf_counts(state: State<AppState>) -> Result<db::ShelfCounts, String> {
    with_library(&state, |library| {
        library.shelf_counts().map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn add_book(state: State<AppState>, draft: BookForm) -> Result<Book, String> {
    let draft = form_to_draft(draft, None)?;
    with_library(&state, |library| {
        library.add_book(&draft).map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn update_book(state: State<AppState>, id: i64, draft: BookForm) -> Result<Book, String> {
    let existing = with_library(&state, |library| stored_cover(library, id))?;
    let draft = form_to_draft(draft, existing)?;
    with_library(&state, |library| {
        library.update_book(id, &draft).map_err(|err| err.to_string())
    })
}

fn stored_cover(library: &Library, id: i64) -> Result<Option<Vec<u8>>, String> {
    let book = library
        .book(id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "That book is no longer in the library".to_string())?;
    let Some(path) = book.cover_path else {
        return Ok(None);
    };
    match std::fs::read(path) {
        Ok(bytes) if bytes.starts_with(b"\x89PNG") => Ok(Some(bytes)),
        _ => Ok(None),
    }
}

#[tauri::command]
pub fn delete_book(state: State<AppState>, id: i64) -> Result<(), String> {
    with_library(&state, |library| {
        library.delete_book(id).map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn create_category(state: State<AppState>, name: String) -> Result<db::NameCount, String> {
    create_catalog_name(&state, name, "Enter a category name.", |library, name| {
        library.create_category(name)
    })
}

#[tauri::command]
pub fn create_tag(state: State<AppState>, name: String) -> Result<db::NameCount, String> {
    create_catalog_name(&state, name, "Enter a tag name.", |library, name| {
        library.create_tag(name)
    })
}

fn create_catalog_name(
    state: &AppState,
    name: String,
    empty: &str,
    insert: impl FnOnce(&Library, &str) -> Result<db::NameCount, db::DbError>,
) -> Result<db::NameCount, String> {
    let name = require_name(name, empty)?;
    with_library(state, |library| {
        insert(library, &name).map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn create_list(state: State<AppState>, name: String) -> Result<BookList, String> {
    let name = require_name(name, "Enter a list name.")?;
    with_library(&state, |library| {
        library.create_list(&name).map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn rename_category(state: State<AppState>, id: i64, name: String) -> Result<(), String> {
    let name = require_name(name, "Enter a category name.")?;
    change_catalog(&state, "category", |library| {
        library.rename_category(id, &name)
    })
}

#[tauri::command]
pub fn rename_tag(state: State<AppState>, id: i64, name: String) -> Result<(), String> {
    let name = require_name(name, "Enter a tag name.")?;
    change_catalog(&state, "tag", |library| library.rename_tag(id, &name))
}

#[tauri::command]
pub fn rename_list(state: State<AppState>, id: i64, name: String) -> Result<(), String> {
    let name = require_name(name, "Enter a list name.")?;
    change_catalog(&state, "list", |library| library.rename_list(id, &name))
}

#[tauri::command]
pub fn delete_category(state: State<AppState>, id: i64) -> Result<(), String> {
    change_catalog(&state, "category", |library| library.delete_category(id))
}

#[tauri::command]
pub fn delete_tag(state: State<AppState>, id: i64) -> Result<(), String> {
    change_catalog(&state, "tag", |library| library.delete_tag(id))
}

#[tauri::command]
pub fn delete_list(state: State<AppState>, id: i64) -> Result<(), String> {
    change_catalog(&state, "list", |library| library.delete_list(id))
}

#[tauri::command]
pub fn move_category(state: State<AppState>, id: i64, direction: i32) -> Result<(), String> {
    move_catalog(&state, "category", direction, |library| {
        library.move_category(id, direction)
    })
}

#[tauri::command]
pub fn move_tag(state: State<AppState>, id: i64, direction: i32) -> Result<(), String> {
    move_catalog(&state, "tag", direction, |library| {
        library.move_tag(id, direction)
    })
}

#[tauri::command]
pub fn move_list(state: State<AppState>, id: i64, direction: i32) -> Result<(), String> {
    move_catalog(&state, "list", direction, |library| {
        library.move_list(id, direction)
    })
}

#[tauri::command]
pub fn sort_category(state: State<AppState>, mode: String) -> Result<(), String> {
    sort_catalog(&state, "category", &mode, |library, sort| {
        library.sort_category(sort)
    })
}

#[tauri::command]
pub fn sort_tag(state: State<AppState>, mode: String) -> Result<(), String> {
    sort_catalog(&state, "tag", &mode, |library, sort| {
        library.sort_tag(sort)
    })
}

#[tauri::command]
pub fn sort_list(state: State<AppState>, mode: String) -> Result<(), String> {
    sort_catalog(&state, "list", &mode, |library, sort| {
        library.sort_list(sort)
    })
}

#[tauri::command]
pub fn set_category_color(state: State<AppState>, id: i64, color: String) -> Result<(), String> {
    let color = parse_color(&color)?;
    change_catalog(&state, "category", |library| {
        library.set_category_color(id, &color)
    })
}

#[tauri::command]
pub fn set_tag_color(state: State<AppState>, id: i64, color: String) -> Result<(), String> {
    let color = parse_color(&color)?;
    change_catalog(&state, "tag", |library| library.set_tag_color(id, &color))
}

#[tauri::command]
pub fn set_list_color(state: State<AppState>, id: i64, color: String) -> Result<(), String> {
    let color = parse_color(&color)?;
    change_catalog(&state, "list", |library| library.set_list_color(id, &color))
}

fn require_name(name: String, empty: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        Err(empty.to_string())
    } else {
        Ok(name.to_string())
    }
}

fn change_catalog(
    state: &AppState,
    label: &str,
    action: impl FnOnce(&Library) -> Result<(), db::DbError>,
) -> Result<(), String> {
    with_library(state, |library| {
        action(library).map_err(|err| match err {
            db::DbError::NotFound => format!("That {label} is no longer in the library"),
            other => other.to_string(),
        })
    })
}

fn move_catalog(
    state: &AppState,
    label: &str,
    direction: i32,
    action: impl FnOnce(&Library) -> Result<(), db::DbError>,
) -> Result<(), String> {
    if direction != -1 && direction != 1 {
        return Err("Choose up or down.".to_string());
    }
    change_catalog(state, label, action)
}

fn sort_catalog(
    state: &AppState,
    label: &str,
    mode: &str,
    action: impl FnOnce(&Library, db::CatalogSort) -> Result<(), db::DbError>,
) -> Result<(), String> {
    let sort = match mode {
        "name" => db::CatalogSort::Name,
        "name-desc" => db::CatalogSort::NameDesc,
        "added" => db::CatalogSort::Added,
        _ => {
            return Err(
                "Choose alphabetical, reverse alphabetical, or date added.".to_string(),
            );
        }
    };
    change_catalog(state, label, |library| action(library, sort))
}

#[tauri::command]
pub fn add_book_to_list(state: State<AppState>, list_id: i64, book_id: i64) -> Result<bool, String> {
    with_library(&state, |library| {
        library
            .add_book_to_list(list_id, book_id)
            .map_err(|err| err.to_string())
    })
}

#[tauri::command]
pub fn remove_book_from_list(state: State<AppState>, list_id: i64, book_id: i64) -> Result<(), String> {
    with_library(&state, |library| {
        library
            .remove_book_from_list(list_id, book_id)
            .map_err(|err| err.to_string())
    })
}

const BOOK_SORTS: &[&str] = &[
    "title",
    "title-desc",
    "author-asc",
    "author-desc",
    "year-asc",
    "year-desc",
    "category-asc",
    "category-desc",
    "tag-asc",
    "tag-desc",
    "added-desc",
    "added-asc",
    "modified-desc",
    "modified-asc",
    "rating-desc",
    "rating-asc",
];
const ZOOM_MAX: i32 = 6;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarSections {
    #[serde(default = "default_open")]
    pub category: bool,
    #[serde(default = "default_open")]
    pub tag: bool,
}

impl Default for SidebarSections {
    fn default() -> Self {
        Self {
            category: true,
            tag: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default = "default_reader")]
    pub reader: String,
    #[serde(default = "default_file_manager")]
    pub file_manager: String,
    #[serde(default = "default_zoom")]
    pub zoom: i32,
    #[serde(default = "default_book_sort")]
    pub book_sort: String,
    #[serde(default = "default_book_view")]
    pub book_view: String,
    #[serde(default)]
    pub sidebar: SidebarSections,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            reader: default_reader(),
            file_manager: default_file_manager(),
            zoom: default_zoom(),
            book_sort: default_book_sort(),
            book_view: default_book_view(),
            sidebar: SidebarSections::default(),
        }
    }
}

fn default_reader() -> String {
    "/usr/bin/okular".to_string()
}

fn default_file_manager() -> String {
    "/usr/local/bin/dolphin".to_string()
}

fn default_zoom() -> i32 {
    2
}

fn default_book_sort() -> String {
    "title".to_string()
}

fn default_book_view() -> String {
    "shelf".to_string()
}

fn default_open() -> bool {
    true
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    pub database_path: String,
    pub covers_path: String,
    pub settings_path: String,
    pub reader: String,
    pub file_manager: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsForm {
    pub reader: String,
    pub file_manager: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewSettingsSeed {
    #[serde(default)]
    pub zoom: Option<i32>,
    #[serde(default)]
    pub book_sort: Option<String>,
    #[serde(default)]
    pub book_view: Option<String>,
    #[serde(default)]
    pub sidebar: Option<SidebarSections>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewSettingsForm {
    pub zoom: i32,
    pub book_sort: String,
    pub book_view: String,
    pub sidebar: SidebarSections,
}

#[tauri::command]
pub fn app_settings() -> Result<SettingsView, String> {
    let settings = load_settings()?;
    Ok(SettingsView {
        database_path: db::database_path().to_string_lossy().into_owned(),
        covers_path: db::covers_dir().to_string_lossy().into_owned(),
        settings_path: db::settings_path().to_string_lossy().into_owned(),
        reader: settings.reader,
        file_manager: settings.file_manager,
    })
}

#[tauri::command]
pub fn save_app_settings(settings: SettingsForm) -> Result<(), String> {
    save_app_settings_to(&db::settings_path(), &settings)
}

#[tauri::command]
pub fn prepare_settings(seed: ViewSettingsSeed) -> Result<AppSettings, String> {
    prepare_settings_at(&db::settings_path(), &seed)
}

#[tauri::command]
pub fn save_view_settings(settings: ViewSettingsForm) -> Result<(), String> {
    save_view_settings_to(&db::settings_path(), &settings)
}

#[tauri::command]
pub fn open_book(state: State<AppState>, id: i64) -> Result<(), String> {
    let file = book_pdf(&state, id)?;
    if !file.is_file() {
        return Err("That file is missing".to_string());
    }
    let settings = load_settings()?;
    spawn_command(&settings.reader, &file)
}

#[tauri::command]
pub fn open_book_folder(state: State<AppState>, id: i64) -> Result<(), String> {
    let folder = book_folder(&state, id)?;
    if !folder.is_dir() {
        return Err("That folder is missing.".to_string());
    }
    let settings = load_settings()?;
    spawn_command(&settings.file_manager, &folder)
}

fn book_pdf(state: &AppState, id: i64) -> Result<PathBuf, String> {
    let book = with_library(state, |library| {
        library
            .book(id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "That book is no longer in the library".to_string())
    })?;
    if book.pdf_path.trim().is_empty() {
        return Err("That book has no PDF.".to_string());
    }
    Ok(stored_file(&book.folder_path, &book.pdf_path))
}

fn stored_file(folder: &str, path: &str) -> PathBuf {
    let path = PathBuf::from(path.trim());
    if path.is_absolute() || folder.trim().is_empty() {
        path
    } else {
        PathBuf::from(folder.trim()).join(path)
    }
}

fn book_folder(state: &AppState, id: i64) -> Result<PathBuf, String> {
    let path = with_library(state, |library| {
        library
            .book(id)
            .map_err(|err| err.to_string())?
            .map(|book| book.folder_path)
            .ok_or_else(|| "That book is no longer in the library".to_string())
    })?;
    if path.trim().is_empty() {
        return Err("That book has no folder.".to_string());
    }
    Ok(PathBuf::from(path))
}

fn load_settings() -> Result<AppSettings, String> {
    load_settings_from(&db::settings_path())
}

fn load_settings_from(path: &Path) -> Result<AppSettings, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_settings(&text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(AppSettings::default()),
        Err(err) => Err(err.to_string()),
    }
}

fn parse_settings(text: &str) -> Result<AppSettings, String> {
    let settings: AppSettings =
        serde_json::from_str(text).map_err(|_| "Could not read settings.".to_string())?;
    Ok(normalize_settings(settings))
}

fn save_settings_to(path: &Path, settings: &AppSettings) -> Result<(), String> {
    let value = serde_json::to_value(settings).map_err(|err| err.to_string())?;
    write_settings_value(path, &value)
}

fn save_app_settings_to(path: &Path, settings: &SettingsForm) -> Result<(), String> {
    let mut object = read_settings_object(path)?;
    object.insert(
        "reader".to_string(),
        serde_json::json!(clean_command(&settings.reader, "Enter a program for opening books.")?),
    );
    object.insert(
        "fileManager".to_string(),
        serde_json::json!(clean_command(&settings.file_manager, "Enter a file manager.")?),
    );
    write_settings_value(path, &serde_json::Value::Object(object))
}

fn save_view_settings_to(path: &Path, settings: &ViewSettingsForm) -> Result<(), String> {
    let mut object = read_settings_object(path)?;
    object.insert("zoom".to_string(), serde_json::json!(clamp_zoom(settings.zoom)));
    object.insert(
        "bookSort".to_string(),
        serde_json::json!(canonical_sort(&settings.book_sort)),
    );
    object.insert(
        "bookView".to_string(),
        serde_json::json!(canonical_view(&settings.book_view)),
    );
    object.insert(
        "sidebar".to_string(),
        serde_json::to_value(&settings.sidebar).map_err(|err| err.to_string())?,
    );
    write_settings_value(path, &serde_json::Value::Object(object))
}

fn prepare_settings_at(path: &Path, seed: &ViewSettingsSeed) -> Result<AppSettings, String> {
    let mut object = read_settings_object(path)?;
    let mut changed = !path.exists();
    if !object.contains_key("reader") {
        object.insert("reader".to_string(), serde_json::json!(default_reader()));
        changed = true;
    }
    if !object.contains_key("fileManager") {
        object.insert(
            "fileManager".to_string(),
            serde_json::json!(default_file_manager()),
        );
        changed = true;
    }
    if !object.contains_key("zoom") {
        let zoom = seed.zoom.unwrap_or_else(default_zoom);
        object.insert("zoom".to_string(), serde_json::json!(clamp_zoom(zoom)));
        changed = true;
    }
    if !object.contains_key("bookSort") {
        let sort = seed
            .book_sort
            .as_deref()
            .map(canonical_sort)
            .unwrap_or_else(default_book_sort);
        object.insert("bookSort".to_string(), serde_json::json!(sort));
        changed = true;
    }
    if !object.contains_key("bookView") {
        let view = seed
            .book_view
            .as_deref()
            .map(canonical_view)
            .unwrap_or_else(default_book_view);
        object.insert("bookView".to_string(), serde_json::json!(view));
        changed = true;
    }
    if !object.contains_key("sidebar") {
        let sidebar = seed.sidebar.clone().unwrap_or_default();
        object.insert(
            "sidebar".to_string(),
            serde_json::to_value(&sidebar).map_err(|err| err.to_string())?,
        );
        changed = true;
    } else if sidebar_is_partial(object.get("sidebar")) {
        changed = true;
    }
    let parsed: AppSettings = serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|_| "Could not read settings.".to_string())?;
    let mut settings = normalize_settings(parsed.clone());
    if settings != parsed {
        changed = true;
    }
    if changed {
        keep_latest_commands(path, &mut settings);
        save_settings_to(path, &settings)?;
    }
    Ok(settings)
}

fn keep_latest_commands(path: &Path, settings: &mut AppSettings) {
    let Ok(latest) = read_settings_object(path) else {
        return;
    };
    if let Some(reader) = latest.get("reader").and_then(|value| value.as_str()) {
        if !reader.trim().is_empty() {
            settings.reader = reader.to_string();
        }
    }
    if let Some(file_manager) = latest.get("fileManager").and_then(|value| value.as_str()) {
        if !file_manager.trim().is_empty() {
            settings.file_manager = file_manager.to_string();
        }
    }
}

fn sidebar_is_partial(value: Option<&serde_json::Value>) -> bool {
    let Some(sidebar) = value.and_then(|value| value.as_object()) else {
        return true;
    };
    !sidebar.contains_key("category") || !sidebar.contains_key("tag")
}

fn read_settings_object(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let value: serde_json::Value =
                serde_json::from_str(&text).map_err(|_| "Could not read settings.".to_string())?;
            value
                .as_object()
                .cloned()
                .ok_or_else(|| "Could not read settings.".to_string())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(err) => Err(err.to_string()),
    }
}

fn write_settings_value(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|err| err.to_string())?;
    std::fs::write(path, format!("{text}\n")).map_err(|err| err.to_string())
}

fn normalize_settings(mut settings: AppSettings) -> AppSettings {
    settings.zoom = clamp_zoom(settings.zoom);
    settings.book_sort = canonical_sort(&settings.book_sort);
    settings.book_view = canonical_view(&settings.book_view);
    settings
}

fn clamp_zoom(zoom: i32) -> i32 {
    if (0..=ZOOM_MAX).contains(&zoom) {
        zoom
    } else {
        default_zoom()
    }
}

fn canonical_view(value: &str) -> String {
    if value == "list" {
        "list".to_string()
    } else {
        default_book_view()
    }
}

fn canonical_sort(value: &str) -> String {
    let value = match value {
        "newest" => "added-desc",
        "oldest" => "added-asc",
        other => other,
    };
    if BOOK_SORTS.contains(&value) {
        value.to_string()
    } else {
        default_book_sort()
    }
}

fn clean_command(value: &str, empty: &str) -> Result<String, String> {
    let text = value.trim();
    if command_parts(text).is_err() {
        return Err(empty.to_string());
    }
    Ok(text.to_string())
}

fn command_parts(command: &str) -> Result<(String, Vec<String>), String> {
    let mut parts = command.split_whitespace().map(str::to_string);
    let Some(program) = parts.next() else {
        return Err("Enter a program.".to_string());
    };
    Ok((program, parts.collect()))
}

fn spawn_command(command: &str, path: &Path) -> Result<(), String> {
    let (program, args) = command_parts(command)?;
    let mut child = Command::new(&program)
        .args(&args)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("Could not start {program}. {err}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn cover_response(
    ctx: &tauri::UriSchemeContext<'_, tauri::Wry>,
    request: tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Cow<'static, [u8]>> {
    let missing = || {
        tauri::http::Response::builder()
            .status(404)
            .body(Cow::Owned(Vec::new()))
            .unwrap()
    };
    let Some(id) = book_id_from_path(request.uri().path()) else {
        return missing();
    };
    let Some(state) = ctx.app_handle().try_state::<AppState>() else {
        return missing();
    };
    let path = {
        let guard = match state.library.lock() {
            Ok(guard) => guard,
            Err(_) => return missing(),
        };
        let Ok(library) = &*guard else {
            return missing();
        };
        let Ok(Some(book)) = library.book(id) else {
            return missing();
        };
        let Some(cover) = book.cover_path else {
            return missing();
        };
        let cover = PathBuf::from(cover);
        if !cover.starts_with(library.cover_directory()) {
            return missing();
        }
        cover
    };
    match std::fs::read(&path) {
        Ok(bytes) => tauri::http::Response::builder()
            .status(200)
            .header(tauri::http::header::CONTENT_TYPE, "image/png")
            .header(tauri::http::header::CACHE_CONTROL, "no-store")
            .header(tauri::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(Cow::Owned(bytes))
            .unwrap(),
        Err(_) => missing(),
    }
}

fn book_id_from_path(path: &str) -> Option<i64> {
    let segment = path.rsplit('/').find(|part| !part.is_empty())?;
    let digits = segment.strip_suffix(".png").unwrap_or(segment);
    let id = digits.parse::<i64>().ok()?;
    (id > 0).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rating_accepts_zero_through_five() {
        assert_eq!(parse_rating("").unwrap(), None);
        assert_eq!(parse_rating(" 4 ").unwrap(), Some(4));
        assert_eq!(parse_rating("0").unwrap(), Some(0));
        assert_eq!(parse_rating("5").unwrap(), Some(5));
        assert!(parse_rating("6").is_err());
        assert!(parse_rating("nope").is_err());
    }

    fn form(title: &str, year: &str, path: &str, cover: &str) -> BookForm {
        BookForm {
            title: title.to_string(),
            author: "Ada".to_string(),
            year: year.to_string(),
            folder_path: String::new(),
            pdf_path: path.to_string(),
            epub_path: String::new(),
            cover_path: cover.to_string(),
            categories: " Fiction, fiction ,History".to_string(),
            tags: "unread".to_string(),
            color: String::new(),
            notes: String::new(),
            notes_path: String::new(),
            rating: String::new(),
        }
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ebook-reader-form-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_png() -> Vec<u8> {
        metadata::title_card_png("Cover", "Ada").unwrap()
    }

    #[test]
    fn empty_title_uses_file_stem() {
        let dir = temp_dir();
        let book = dir.join("kindred.epub");
        let cover = dir.join("cover.png");
        std::fs::write(&book, b"epub").unwrap();
        std::fs::write(&cover, sample_png()).unwrap();
        let mut item = form("  ", "", "", "cover.png");
        item.folder_path = dir.to_string_lossy().into_owned();
        item.epub_path = book.to_string_lossy().into_owned();
        let draft = form_to_draft(item, None).unwrap();
        assert_eq!(draft.title, "kindred");
        assert_eq!(draft.author, "Ada");
        assert_eq!(draft.year, None);
        assert_eq!(draft.format, "epub");
        assert_eq!(draft.folder_path, dir.to_string_lossy());
        assert_eq!(draft.epub_path, "kindred.epub");
        assert_eq!(draft.categories, vec!["Fiction", "History"]);
        assert_eq!(draft.tags, vec!["unread"]);
        assert!(draft.cover_png.starts_with(b"\x89PNG"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn year_must_be_numeric() {
        let error =
            form_to_draft(form("Kindred", "nope", "/books/kindred.epub", ""), None).unwrap_err();
        assert_eq!(error, "Year should be a number.");
    }

    #[test]
    fn rejects_unsupported_files_and_bad_covers() {
        let missing = form_to_draft(form("Notes", "", "/books/notes.txt", ""), None).unwrap_err();
        assert_eq!(missing, "PDF book path should be a PDF file.");
        let absent = form_to_draft(form("Kindred", "", "kindred.pdf", ""), None).unwrap_err();
        assert_eq!(absent, "Set a book folder before the PDF book path.");
        let mut epub = form("Kindred", "", "", "");
        epub.epub_path = "/books/notes.txt".to_string();
        assert_eq!(
            form_to_draft(epub, None).unwrap_err(),
            "EPUB book path should be an EPUB file."
        );
        let mut folder = form("Kindred", "", "", "");
        folder.folder_path = "/no/such/books".to_string();
        assert_eq!(
            form_to_draft(folder, None).unwrap_err(),
            "That folder is missing."
        );
        let dir = temp_dir();
        let book = dir.join("kindred.epub");
        std::fs::write(&book, b"epub").unwrap();
        let mut item = form("Kindred", "", "", "missing.png");
        item.folder_path = dir.to_string_lossy().into_owned();
        item.epub_path = "kindred.epub".to_string();
        let cover = form_to_draft(item, None).unwrap_err();
        assert_eq!(cover, "Could not read that cover.");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn entry_without_paths_uses_a_title_card() {
        let draft = form_to_draft(form("Notes", "", "", ""), None).unwrap();
        assert_eq!(draft.title, "Notes");
        assert_eq!(draft.folder_path, "");
        assert_eq!(draft.pdf_path, "");
        assert_eq!(draft.epub_path, "");
        assert_eq!(draft.format, "");
        assert!(draft.cover_png.starts_with(b"\x89PNG"));
        let untitled = form_to_draft(form("  ", "", "  ", "  "), None).unwrap();
        assert_eq!(untitled.title, "Untitled");
        assert_eq!(untitled.pdf_path, "");
    }

    #[test]
    fn notes_path_must_point_at_a_file() {
        let mut blank = form("Notes", "", "", "");
        blank.notes_path = "   ".to_string();
        assert_eq!(form_to_draft(blank, None).unwrap().notes_path, "");

        let mut missing = form("Notes", "", "", "");
        missing.notes_path = "/no/such/notes.txt".to_string();
        assert_eq!(
            form_to_draft(missing, None).unwrap_err(),
            "Set a book folder before the Notes path."
        );

        let dir = temp_dir();
        let notes = dir.join("comments.txt");
        std::fs::write(&notes, b"hello").unwrap();
        let mut item = form("Notes", "", "", "");
        item.folder_path = format!("  {}  ", dir.display());
        item.notes_path = format!("  {}  ", notes.display());
        assert_eq!(form_to_draft(item, None).unwrap().notes_path, "comments.txt");
        let mut outside = form("Notes", "", "", "");
        outside.folder_path = dir.to_string_lossy().into_owned();
        outside.notes_path = "/no/such/notes.txt".to_string();
        assert_eq!(
            form_to_draft(outside, None).unwrap_err(),
            "Notes path should be relative to the book folder."
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn notes_keep_line_breaks_and_drop_outer_space() {
        let mut item = form("Notes", "", "", "");
        item.notes = "  keep this\nline  ".to_string();
        assert_eq!(form_to_draft(item, None).unwrap().notes, "keep this\nline");
    }

    #[test]
    fn book_color_must_be_one_of_the_palette() {
        let mut item = form("Notes", "", "", "");
        item.color = "ff5ea7ef".to_string();
        assert_eq!(form_to_draft(item, None).unwrap().color, "#5ea7ef");
        let mut yellow = form("Notes", "", "", "");
        yellow.color = "#FCE94F".to_string();
        assert_eq!(form_to_draft(yellow, None).unwrap().color, "#fce94f");
        let mut unknown = form("Notes", "", "", "");
        unknown.color = "#000000".to_string();
        assert_eq!(
            form_to_draft(unknown, None).unwrap_err(),
            "Choose one of the colors."
        );
    }

    #[test]
    fn missing_cover_path_uses_the_first_page() {
        let dir = temp_dir();
        let book = dir.join("hello.pdf");
        std::fs::write(&book, minimal_pdf()).unwrap();
        let mut item = form("", "", "hello.pdf", "");
        item.folder_path = dir.to_string_lossy().into_owned();
        let draft = form_to_draft(item, None).unwrap();
        assert_eq!(draft.title, "hello");
        assert_eq!(draft.format, "pdf");
        assert_eq!(draft.pdf_path, "hello.pdf");
        assert!(draft.cover_png.starts_with(b"\x89PNG"));
        let mut kept_form = form("Hello", "", "hello.pdf", "");
        kept_form.folder_path = dir.to_string_lossy().into_owned();
        let kept = form_to_draft(kept_form, Some(sample_png())).unwrap();
        assert_eq!(kept.cover_png, sample_png());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn minimal_pdf() -> Vec<u8> {
        let objects = [
            b"1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n".to_vec(),
            b"2 0 obj<</Type/Pages/Count 1/Kids[3 0 R]>>endobj\n".to_vec(),
            b"3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 400]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n".to_vec(),
            b"4 0 obj<</Length 44>>stream\nBT /F1 24 Tf 40 200 Td (Hello) Tj ET\nendstream\nendobj\n".to_vec(),
            b"5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n".to_vec(),
        ];
        let mut body = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for object in &objects {
            offsets.push(body.len());
            body.extend_from_slice(object);
        }
        let xref_at = body.len();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for offset in offsets {
            xref.push_str(&format!("{offset:010} 00000 n \n"));
        }
        xref.push_str(&format!(
            "trailer<</Size {}/Root 1 0 R>>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        ));
        body.extend(xref.as_bytes());
        body
    }

    #[test]
    fn scope_json_uses_kind_tag() {
        let scope: ScopeQuery = serde_json::from_str(r#"{"kind":"list","id":3}"#).unwrap();
        assert!(matches!(scope, ScopeQuery::List { id: 3 }));
        let author: ScopeQuery =
            serde_json::from_str(r#"{"kind":"author","author":"Octavia Butler"}"#).unwrap();
        assert!(matches!(author, ScopeQuery::Author { author } if author == "Octavia Butler"));
        let category: ScopeQuery =
            serde_json::from_str(r#"{"kind":"category","name":"Fiction"}"#).unwrap();
        assert!(matches!(category, ScopeQuery::Category { name } if name == "Fiction"));
        let tag: ScopeQuery = serde_json::from_str(r#"{"kind":"tag","name":"unread"}"#).unwrap();
        assert!(matches!(tag, ScopeQuery::Tag { name } if name == "unread"));
    }

    #[test]
    fn library_paths_follow_the_catalog_directories() {
        let paths = library_paths();
        assert!(paths.database_path.ends_with("ebook-reader/library.db"));
        assert!(paths.covers_path.ends_with("ebook-reader/covers"));
        let json = serde_json::to_value(&paths).unwrap();
        assert_eq!(json["databasePath"], paths.database_path);
        assert_eq!(json["coversPath"], paths.covers_path);
    }

    #[test]
    fn cover_urls_use_the_book_id() {
        assert_eq!(book_id_from_path("/12"), Some(12));
        assert_eq!(book_id_from_path("/12.png"), Some(12));
        assert_eq!(book_id_from_path("/"), None);
        assert_eq!(book_id_from_path("/0"), None);
    }

    #[test]
    fn command_keeps_extra_arguments() {
        let (program, args) = command_parts("flatpak run org.kde.okular").unwrap();
        assert_eq!(program, "flatpak");
        assert_eq!(args, ["run", "org.kde.okular"]);
        assert!(command_parts("   ").is_err());
    }

    #[test]
    fn settings_roundtrip_and_defaults() {
        let dir = temp_dir();
        let missing = load_settings_from(&dir.join("absent.json")).unwrap();
        assert_eq!(missing, AppSettings::default());
        assert_eq!(missing.reader, "/usr/bin/okular");
        assert_eq!(missing.file_manager, "/usr/local/bin/dolphin");
        assert_eq!(missing.zoom, 2);
        assert_eq!(missing.book_sort, "title");
        assert_eq!(missing.book_view, "shelf");
        assert!(missing.sidebar.category && missing.sidebar.tag);

        let path = dir.join("settings.json");
        let mut stored = AppSettings::default();
        stored.reader = "ebook-viewer".to_string();
        stored.file_manager = "dolphin".to_string();
        stored.zoom = 4;
        stored.book_sort = "rating-desc".to_string();
        stored.sidebar.tag = false;
        save_settings_to(&path, &stored).unwrap();
        let loaded = load_settings_from(&path).unwrap();
        assert_eq!(loaded, stored);
        assert!(clean_command("  ", "Enter a program for opening books.").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prepare_settings_keeps_the_file_and_fills_view_preferences() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\n  \"reader\": \"ebook-viewer\"\n}\n").unwrap();
        let seed = ViewSettingsSeed {
            zoom: Some(5),
            book_sort: Some("newest".to_string()),
            book_view: Some("list".to_string()),
            sidebar: Some(SidebarSections {
                category: false,
                tag: true,
            }),
        };
        let prepared = prepare_settings_at(&path, &seed).unwrap();
        assert_eq!(prepared.reader, "ebook-viewer");
        assert_eq!(prepared.file_manager, "/usr/local/bin/dolphin");
        assert_eq!(prepared.zoom, 5);
        assert_eq!(prepared.book_sort, "added-desc");
        assert_eq!(prepared.book_view, "list");
        assert!(!prepared.sidebar.category);
        assert!(prepared.sidebar.tag);

        let again = prepare_settings_at(
            &path,
            &ViewSettingsSeed {
                zoom: Some(0),
                book_sort: Some("title".to_string()),
                book_view: Some("shelf".to_string()),
                sidebar: Some(SidebarSections::default()),
            },
        )
        .unwrap();
        assert_eq!(again.zoom, 5);
        assert_eq!(again.book_sort, "added-desc");
        assert_eq!(again.book_view, "list");
        assert!(!again.sidebar.category);

        save_app_settings_to(
            &path,
            &SettingsForm {
                reader: "okular --unique".to_string(),
                file_manager: "dolphin".to_string(),
            },
        )
        .unwrap();
        let kept = load_settings_from(&path).unwrap();
        assert_eq!(kept.reader, "okular --unique");
        assert_eq!(kept.zoom, 5);
        assert_eq!(kept.book_sort, "added-desc");

        save_view_settings_to(
            &path,
            &ViewSettingsForm {
                zoom: 9,
                book_sort: "oldest".to_string(),
                book_view: "nope".to_string(),
                sidebar: SidebarSections {
                    category: true,
                    tag: false,
                },
            },
        )
        .unwrap();
        let viewed = load_settings_from(&path).unwrap();
        assert_eq!(viewed.reader, "okular --unique");
        assert_eq!(viewed.file_manager, "dolphin");
        assert_eq!(viewed.zoom, 2);
        assert_eq!(viewed.book_sort, "added-asc");
        assert_eq!(viewed.book_view, "shelf");
        assert!(viewed.sidebar.category);
        assert!(!viewed.sidebar.tag);
        let _ = std::fs::remove_dir_all(dir);
    }
}
