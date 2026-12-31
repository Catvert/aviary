//! Interface graphique gpui.
//!
//! The UI communicates with the runtime through `Cmd`/`Evt` channels and uses gpui
//! (Zed's framework) with gpui-component. The main window hosts `AviaryApp`;
//! detached composers and messages use actual OS windows.

mod account_selector;
mod addresses;
mod app;
mod attachments;
mod auth_view;
mod blitz_body;
mod block_editor;
mod calendar_view;
mod components;
mod compose;
mod composer_core;
mod contacts_view;
mod datefmt;
mod event_compose;
mod events;
mod icons;
mod image_lightbox;
mod inbox;
mod inline_images;
mod kanban_view;
mod logs_view;
mod memory;
mod motion;
mod quick_actions;
mod rich_clipboard;
mod session_store;
mod settings;
mod settings_view;
mod shortcuts;
mod snooze;
mod spellcheck;
mod state;
mod tag_menu;
mod theme;
// `crate::mailto` reuses the address parsing here rather than growing a second,
// subtly different one.
pub(crate) mod util;
mod viewer;

use crate::single_instance::ExternalRequest;
use gpui_kit::{px, size, App, AppContext, Bounds, WindowBounds, WindowOptions};
use rust_embed::RustEmbed;

pub use settings::Settings;

#[cfg(test)]
const I18N_EN: &str = include_str!("../../assets/i18n/en.json");
#[cfg(test)]
const I18N_FR: &str = include_str!("../../assets/i18n/fr.json");
#[cfg(test)]
const I18N_ZH_CN: &str = include_str!("../../assets/i18n/zh-CN.json");

/// Fonts shared by the gpui text engine and Blitz renderer.
/// Registering them in gpui does not automatically expose them to
/// Parley/Fontique, which maintains its own collection (see `blitz_body`).
const INTER_FONT: &[u8] = include_bytes!("../../assets/fonts/Inter.ttf");
const INTER_BOLD_FONT: &[u8] = include_bytes!("../../assets/fonts/Inter-Bold.ttf");
const JETBRAINS_MONO_FONT: &[u8] = include_bytes!("../../assets/fonts/JetBrainsMono.ttf");
/// Color bitmap font used by gpui. On Linux gpui recognizes its
/// `NotoColorEmoji` PostScript name and switches to the RGBA glyph pipeline.
const NOTO_COLOR_EMOJI_FONT: &[u8] = include_bytes!("../../assets/fonts/NotoColorEmoji.ttf");

/// Assets embedded in the binary and served to gpui through `AssetSource`.
/// App icons take precedence; GPUI Kit supplies fallback icons for its widgets.
///
/// Fonts are deliberately *not* embedded here: nothing ever asks the asset
/// source for one — gpui gets them from the `include_bytes!` constants above
/// and Fontique from the same constants (`blitz_body::paint`) — so listing
/// them would put every `.ttf` in the binary a second time, Noto Color Emoji's
/// 10 MB included.
#[derive(RustEmbed)]
#[folder = "assets"]
#[include = "icons/**/*.svg"]
struct Assets;

impl gpui_kit::AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        // Message inline `cid:` images, registered when displayed
        // (voir `inline_images`).
        if let Some(bytes) = inline_images::load(path) {
            return Ok(Some(std::borrow::Cow::Owned(bytes)));
        }
        Ok(Self::get(path)
            .map(|f| f.data)
            .or_else(|| gpui_kit::assets::Assets::get(path).map(|f| f.data)))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<gpui_kit::SharedString>> {
        let mut paths: Vec<gpui_kit::SharedString> = Self::iter()
            .chain(gpui_kit::assets::Assets::iter())
            .filter(|p| p.starts_with(path))
            .map(|p| p.to_string().into())
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

fn install_i18n(language: settings::LanguageChoice) {
    set_i18n_language(language);
}

pub(super) fn set_i18n_language(language: settings::LanguageChoice) {
    let locale = language.to_lang_id();
    // Each `rust-i18n` catalog owns its locale state. Keep Aviary and the
    // component library in sync so built-in menus follow the live preference.
    rust_i18n::set_locale(locale);
    gpui_kit::component::set_locale(locale);
}

fn install_fonts(cx: &mut App) {
    let fonts = [
        INTER_FONT,
        INTER_BOLD_FONT,
        JETBRAINS_MONO_FONT,
        NOTO_COLOR_EMOJI_FONT,
    ];
    if let Err(e) = cx
        .text_system()
        .add_fonts(fonts.into_iter().map(std::borrow::Cow::Borrowed).collect())
    {
        log::warn!("failed to load embedded fonts: {e:#}");
    }
}

/// `external_requests` carries what other invocations of the binary asked for —
/// a `mailto:` URL clicked on the desktop, or a plain "come to the front". It
/// already holds this process's own launch request (see `single_instance`), so
/// the first one is served exactly like the ones that arrive later.
///
/// `request_sender` feeds that same channel from inside the app. macOS needs
/// it: the Finder does not put a `mailto:` on the command line, it sends an
/// Apple Event to the running application, which gpui surfaces as
/// `on_open_urls`. Everywhere else the callback simply never fires.
pub fn run(
    external_requests: tokio::sync::mpsc::UnboundedReceiver<ExternalRequest>,
    request_sender: tokio::sync::mpsc::UnboundedSender<ExternalRequest>,
) {
    let mut settings = Settings::load();
    install_i18n(settings.global.language);
    settings.global.ai.ensure_prompt_defaults();
    settings.save();

    let application = gpui_kit::application().with_assets(Assets);

    // A URL handed over by the desktop goes through the same parser as one read
    // from `argv`, with the same refusals (no `attach`, no unknown headers): it
    // comes from a web page or a mail, never from the user. The handler must be
    // registered before `run`, since the launch event can arrive immediately.
    application.on_open_urls(move |urls| {
        for url in urls {
            match crate::mailto::parse(&url) {
                Some(request) => {
                    let _ = request_sender.send(ExternalRequest::Compose(request));
                }
                None => log::warn!("ignoring an unsupported URL from the desktop"),
            }
        }
    });

    application.run(move |cx| {
        // Intercept inline `aviary-cid/...` images (see inline_images).
        let default_client = cx.http_client();
        cx.set_http_client(std::sync::Arc::new(inline_images::CidHttpClient::new(
            default_client,
        )));
        gpui_kit::init(cx);
        components::block_input::init(cx);
        addresses::init(cx);
        block_editor::init(cx);
        spellcheck::warm_up();
        shortcuts::init(cx);
        install_fonts(cx);
        theme::apply(&settings.global, None, cx);

        let bounds = Bounds::centered(None, size(px(1100.), px(700.)), cx);
        // `Maximized` still carries these bounds: they become the restore size
        // once the user unmaximizes.
        let window_bounds = if settings.global.start_maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        };
        cx.activate(true);
        let opened = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(window_bounds),
                titlebar: Some(gpui_kit::component::TitleBar::title_bar_options()),
                app_id: Some("aviary".into()),
                ..Default::default()
            },
            cx,
            move |window, cx| {
                cx.new(|cx| app::AviaryApp::new(settings, external_requests, window, cx))
            },
        );
        cx.spawn(async move |_| {
            opened.await.expect("failed to open the main window");
        })
        .detach();
    });
}

#[cfg(test)]
mod i18n_tests {
    use super::{I18N_EN, I18N_FR, I18N_ZH_CN};
    use std::collections::{BTreeMap, BTreeSet};

    fn catalog(source: &str) -> BTreeMap<String, String> {
        serde_json::from_str(source).expect("valid rust-i18n JSON catalog")
    }

    fn placeholders(value: &str) -> BTreeSet<&str> {
        value
            .split("%{")
            .skip(1)
            .filter_map(|tail| tail.split_once('}').map(|(name, _)| name.trim()))
            .filter(|name| !name.is_empty())
            .collect()
    }

    #[test]
    fn translation_catalogs_have_matching_keys_and_placeholders() {
        let en = catalog(I18N_EN);
        let fr = catalog(I18N_FR);
        let zh = catalog(I18N_ZH_CN);
        let en_keys: BTreeSet<_> = en.keys().collect();
        let fr_keys: BTreeSet<_> = fr.keys().collect();
        let zh_keys: BTreeSet<_> = zh.keys().collect();
        assert_eq!(en_keys, fr_keys, "translation catalog keys differ");
        assert_eq!(en_keys, zh_keys, "translation catalog keys differ");

        for key in en_keys {
            assert_eq!(
                placeholders(&en[key]),
                placeholders(&fr[key]),
                "placeholder mismatch for translation key {key}"
            );
            assert_eq!(
                placeholders(&en[key]),
                placeholders(&zh[key]),
                "placeholder mismatch for translation key {key}"
            );
        }
    }

    #[test]
    fn default_ai_prompts_keep_their_multiline_templates() {
        let fr = catalog(I18N_FR);
        let prompt = &fr["settings-ai-default-prompt-generate"];
        assert!(prompt.contains("\n\nInstructions :\n[[instruction]]"));
        assert!(prompt.contains("\n\nObjet (contexte uniquement) :\n[[subject]]"));
        assert!(prompt.ends_with("[[body]]"));

        let reader_prompt = &fr["settings-ai-default-reader-translation-prompt"];
        assert!(reader_prompt.contains("\n\nLangue cible :\n[[instruction]]"));
        assert!(reader_prompt.contains("\n\nObjet informatif :\n[[subject]]"));
        assert!(!reader_prompt.contains("[[body]]"));
        assert_eq!(
            fr["settings-ai-default-reader-translation-target"],
            "français"
        );

        let zh = catalog(I18N_ZH_CN);
        let prompt = &zh["settings-ai-default-prompt-generate"];
        assert!(prompt.contains("\n\n说明：\n[[instruction]]"));
        assert!(prompt.contains("\n\n主题（仅作背景参考）：\n[[subject]]"));
        assert!(prompt.ends_with("[[body]]"));

        let reader_prompt = &zh["settings-ai-default-reader-translation-prompt"];
        assert!(reader_prompt.contains("\n\n目标语言：\n[[instruction]]"));
        assert!(reader_prompt.contains("\n\n参考主题：\n[[subject]]"));
        assert!(!reader_prompt.contains("[[body]]"));
        assert_eq!(zh["settings-ai-default-reader-translation-target"], "中文");
    }

    #[test]
    fn rust_i18n_embeds_and_interpolates_every_locale() {
        assert_eq!(
            rust_i18n::t!("status-connected", locale = "en"),
            "Connected"
        );
        assert_eq!(rust_i18n::t!("status-connected", locale = "fr"), "Connecté");
        assert_eq!(
            rust_i18n::t!("status-connected", locale = "zh-CN"),
            "已连接"
        );
        assert_eq!(
            rust_i18n::t!("status-connected-as", locale = "fr", label = "Camille"),
            "Connecté · Camille"
        );
        assert_eq!(
            rust_i18n::t!("status-connected-as", locale = "zh-CN", label = "Camille"),
            "已连接 · Camille"
        );
    }
}

#[cfg(test)]
mod asset_tests {
    use super::Assets;
    use gpui_kit::AssetSource;

    #[test]
    fn kit_icons_are_available_without_replacing_app_overrides() {
        for path in gpui_kit::assets::Assets::iter() {
            let expected = Assets::get(&path)
                .or_else(|| gpui_kit::assets::Assets::get(&path))
                .expect("listed asset exists");
            assert_eq!(Assets.load(&path).unwrap().unwrap(), expected.data);
        }
        let paths = Assets.list("icons/").unwrap();
        assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(Assets
            .load("icons/missing-test-icon.svg")
            .unwrap()
            .is_none());
    }
}
