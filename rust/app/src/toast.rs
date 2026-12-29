//! Windows notifications: the song, and what the updates do.

use std::path::Path;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
use windows::core::{HSTRING, Result, w};

const APP: &str = "Tapline.Rust";

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Windows shows notifications only of apps it knows by name.
fn register() {
    let name: Vec<u16> = "Tapline".encode_utf16().chain([0]).collect();
    let key = HSTRING::from(format!(r"Software\Classes\AppUserModelId\{APP}"));
    let size = (name.len() * 2) as u32;
    // SAFETY: the size is that of the data.
    let result = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &key,
            w!("DisplayName"),
            REG_SZ.0,
            Some(name.as_ptr().cast()),
            size,
        )
    };
    if result.is_err() {
        log::warn!("can't register for notifications: {result:?}");
    }
}

pub fn show_song(title: &str, artist: &str, picture: Option<&[u8]>) -> Result<()> {
    let file = std::env::temp_dir().join("Tapline-artwork.jpg");
    let image = picture.filter(|picture| std::fs::write(&file, picture).is_ok()).map(|_| image(&file));
    let artist = if artist.is_empty() { "Now Playing via AirPlay" } else { artist };
    show("song", title, artist, &image.unwrap_or_default())
}

/// `tag`: the next one with the same takes its place.
pub fn show(tag: &str, title: &str, text: &str, image: &str) -> Result<()> {
    register();
    let xml = format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text>{}</binding></visual><audio silent="true"/></toast>"#,
        escape(title),
        escape(text),
        image,
    );
    let document = XmlDocument::new()?;
    document.LoadXml(&xml.into())?;
    let toast = ToastNotification::CreateToastNotification(&document)?;
    toast.SetTag(&tag.into())?;
    ToastNotificationManager::CreateToastNotifierWithId(&APP.into())?.Show(&toast)
}

fn image(file: &Path) -> String {
    let source = format!("file:///{}", file.display()).replace('\\', "/");
    format!(r#"<image placement="appLogoOverride" src="{}"/>"#, escape(&source))
}
