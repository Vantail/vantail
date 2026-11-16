//! Windows and their webviews.
//!
//! Every window is identified by a **label** - a string the application
//! chooses, with `main` created at startup from the config. Labels are how
//! JavaScript names a window, how responses find their way back to the window
//! that made the call, and how events are addressed.
//!
//! Each webview gets its own IPC handler that stamps its label onto every
//! request, so the router always knows who is asking without JavaScript
//! having to say.

use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Fullscreen, Window, WindowBuilder, WindowId};
use wry::{WebView, WebViewBuilder};

use std::sync::Arc;

use crate::chrome::titlebar;
use crate::config::{
    CloseBehavior, TitleBarButtons, TitleBarStyle, WindowConfig,
};
use crate::error::ApiError;
use crate::ipc::{Outgoing, Request, UserEvent};
use crate::state::Runtime;
use crate::webview;

/// The window the runtime creates at startup.
pub const MAIN: &str = "main";

pub struct WindowEntry {
    pub label: String,
    /// Size limits the application asked for, remembered so they can be taken
    /// off while the window is maximised and put back afterwards. See
    /// `api::window::set_maximized`.
    pub min_size: Option<LogicalSize<f64>>,
    pub max_size: Option<LogicalSize<f64>>,
    /// What this window's close button does. Starts from the config and can
    /// be changed at runtime with `window.setCloseBehavior`.
    pub close_behavior: CloseBehavior,
    /// Whether this window currently has focus.
    ///
    /// Tracked from the events rather than queried, because the tray needs to
    /// tell "hidden" from "open but behind something" and those want
    /// different things to happen.
    pub focused: bool,
    /// Whether this window is currently drawing its own title bar, and what
    /// the config asked for in the first place.
    ///
    /// The original matters when switching back: an application that started
    /// with `decorations: false` should not gain a frame it never wanted just
    /// because it turned a hidden title bar off again.
    pub title_bar_style: TitleBarStyle,
    /// A height the application asked for, rather than the platform's.
    pub title_bar_height: Option<f64>,
    /// An explicit traffic light position, if the application set one.
    pub traffic_lights: Option<(f64, Option<f64>)>,
    /// Whether the platform's own window buttons are hidden, so the
    /// application can draw its own.
    pub buttons_hidden: bool,
    /// What the title bar in force measures, before anything moved. Re-taken
    /// when the bar changes shape, because a taller one puts the window
    /// buttons somewhere else.
    pub native_title_bar: titlebar::Native,
    /// What the platform's own title bar measured, taken once before anything
    /// grew it or moved anything in it. Both the height to fall back to and
    /// the position to put the window buttons back to - neither can be read
    /// off a window that has already been changed, which is how "put them
    /// back" quietly stopped putting them back.
    pub platform_bar: titlebar::Native,
    /// The shape the title bar should keep, read by the watcher below whenever
    /// AppKit lays the window out again.
    pub title_bar_shape: titlebar::Keeper,
    /// Puts the bar's height back from inside AppKit's own layout, which is
    /// the only place it is not already too late. Dropped with the window.
    #[allow(dead_code)]
    pub title_bar_watch: titlebar::Watch,
    // Only the platforms that toggle the frame need this; macOS switches the
    // title bar without touching the decorations at all.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub decorations: bool,
    /// Current inner size in logical pixels.
    ///
    /// Tracked rather than queried: on macOS `Window::inner_size` keeps
    /// reporting the size the window was created with even after it has
    /// actually resized. The `Resized` events are correct, so the event loop
    /// keeps this in step and `window.size` answers from it.
    pub size: LogicalSize<f64>,
    // Declared before `window`: struct fields drop in declaration order, and
    // the webview holds a raw handle into the window it was built on.
    /// Animate maximise and restore, rather than snapping. macOS only.
    pub animate_zoom: bool,

    /// The corner radii, kept because a shape mask has to be rebuilt from the
    /// new bounds every time the window changes size.
    pub corner_radii: Option<crate::config::Radii>,

    /// Where the window was before it was maximised, so a snap can put it
    /// back. AppKit keeps its own copy for an animated zoom; this is the one
    /// for when we set the frame ourselves.
    pub restore_frame: Option<(f64, f64, f64, f64)>,

    /// The pages allowed to hear from the runtime. See `webview::Origins`.
    pub origins: webview::Origins,

    pub webview: WebView,
    pub window: Window,
}

impl WindowEntry {
    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    /// Switch between an ordinary title bar and one the application draws in.
    ///
    /// The same three calls the builder makes, except after the fact - macOS
    /// lets all of them be changed on a live window. Everywhere else the only
    /// lever is the frame itself, so this is `set_decorations`, and switching
    /// back restores what the config asked for rather than assuming a frame.
    ///
    /// The page is told: the CSS variables and the bridge are updated in
    /// place, so a toolbar sized from them resizes with the change instead of
    /// keeping numbers that are no longer true.
    pub fn set_title_bar_style(
        &mut self,
        style: TitleBarStyle,
    ) -> titlebar::Metrics {
        let hidden = style == TitleBarStyle::Hidden;

        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowExtMacOS;

            self.window.set_fullsize_content_view(hidden);
            self.window.set_titlebar_transparent(hidden);
            set_title_visible(&self.window, !hidden);
        }

        #[cfg(not(target_os = "macos"))]
        {
            self.window.set_decorations(if hidden {
                false
            } else {
                self.decorations
            });
        }

        self.title_bar_style = style;
        self.remeasure()
    }

    /// Ask for a bar of a particular height, or `None` for the platform's own.
    ///
    /// Taller is the browser-toolbar case, and the traffic lights move to the
    /// middle of it - the part that is easy to get wrong by hand, and obvious
    /// the moment it is wrong.
    pub fn set_title_bar_height(
        &mut self,
        height: Option<f64>,
    ) -> titlebar::Metrics {
        self.title_bar_height = height;
        self.remeasure()
    }

    /// Hand the window buttons over to the application, or take them back.
    ///
    /// Hiding them zeroes `insetLeft`, which is the same signal the platforms
    /// without any already give - so a page that draws its own controls when
    /// nothing is reserved needs no new branch for this.
    pub fn set_buttons_hidden(&mut self, hidden: bool) -> titlebar::Metrics {
        self.buttons_hidden = hidden;
        titlebar::set_buttons_hidden(&self.window, hidden);
        self.remeasure()
    }

    /// Place the traffic lights by hand, instead of centring them.
    pub fn set_traffic_lights(
        &mut self,
        position: Option<(f64, Option<f64>)>,
    ) -> titlebar::Metrics {
        self.traffic_lights = position;
        self.remeasure()
    }

    /// Put the window buttons back where they were asked to be.
    ///
    /// AppKit re-lays the title bar out whenever the window resizes, which
    /// undoes any frame that was set - so a window whose lights were moved
    /// loses them the moment the user drags a corner, and gets them back only
    /// on the next call that happened to remeasure. Nothing about the metrics
    /// changes with the width, so this places them again and leaves the page
    /// alone.
    /// Rebuild the corner shape for the window's new size.
    ///
    /// On macOS only four different radii need it: one radius is a
    /// `cornerRadius`, which follows the layer on its own. A Windows region is
    /// fixed geometry whatever the radii are, so there it is every time.
    pub fn reshape_corners(&self) {
        let Some(radii) = self.corner_radii else {
            return;
        };
        if cfg!(target_os = "macos") && radii.uniform().is_some() {
            return;
        }
        round_corners(&self.window, &self.webview, Some(radii), None);
    }

    pub fn reapply_title_bar(&mut self) {
        if self.title_bar_style != TitleBarStyle::Hidden {
            return;
        }
        self.refit();
    }

    /// Put the platform's bar into the shape the request asks for.
    ///
    /// A height greater than the ordinary bar's is a request macOS can answer
    /// itself, and its answer is worth having: it centres the window buttons
    /// in the taller bar and keeps them there while the window is resized,
    /// which moving them cannot do. The measurement is retaken because the
    /// buttons are somewhere else afterwards.
    /// Shape the title bar to the height in force, and measure what resulted.
    ///
    /// Only while the platform is still drawing the buttons. With them hidden
    /// there is no container worth growing - the application draws the bar and
    /// everything in it - and the height it asked for is simply the answer.
    fn refit(&mut self) -> f64 {
        let wanted = if self.title_bar_style == TitleBarStyle::Hidden
            && !self.buttons_hidden
        {
            self.title_bar_height
        } else {
            None
        };
        let height = titlebar::fit(
            &self.window,
            wanted,
            self.platform_bar,
            self.traffic_lights,
            &self.title_bar_shape,
        );
        self.native_title_bar = titlebar::native(&self.window);
        height
    }

    /// Measure again and tell the page, after anything that changes the sums.
    fn remeasure(&mut self) -> titlebar::Metrics {
        let height = self.refit();
        let metrics = match self.title_bar_style {
            TitleBarStyle::Hidden => titlebar::metrics_for(
                self.native_title_bar,
                height,
                !self.buttons_hidden,
            ),
            TitleBarStyle::Default => titlebar::Metrics::none(),
        };
        self.publish_title_bar(metrics);
        metrics
    }

    /// Put the measured metrics back into the live page.
    fn publish_title_bar(&self, metrics: titlebar::Metrics) {
        let script = crate::webview::title_bar_script(metrics);
        if let Err(error) = self.webview.evaluate_script(&script) {
            eprintln!(
                "vantail: could not update the title bar metrics in `{}`: {error}",
                self.label
            );
        }
    }

    /// Push a response or event into this window.
    ///
    /// Only while the window shows one of the application's own pages:
    /// broadcasts carry the application's own data - shared state,
    /// `app.emit` payloads - and a page reached by a link was never meant to
    /// see them.
    ///
    /// The check fails closed. A URL with no host - `about:blank` between
    /// loads, and `blob:` and `data:` documents, which are scriptable - is not
    /// the application's origin, so nothing is pushed to it either. Asking
    /// "is this another site?" instead let those through, because a hostless
    /// URL was nobody's site.
    pub fn deliver(&self, outgoing: &Outgoing) {
        let on_own_page = match self.webview.url() {
            Ok(url) => self.origins.allows(&url),
            Err(_) => false,
        };
        if !on_own_page {
            return;
        }
        if let Err(error) = self.webview.evaluate_script(&outgoing.to_script())
        {
            eprintln!(
                "vantail: could not reach window `{}`: {error}",
                self.label
            );
        }
    }
}

#[derive(Default)]
pub struct WindowManager {
    /// A `Vec` rather than a map: applications have a handful of windows, and
    /// creation order is the order `window.list()` should report.
    entries: Vec<WindowEntry>,
    /// Hidden print jobs. Each owns a window that is never shown and never
    /// listed - kept here rather than in `Runtime` because a job owns a
    /// `WebView`, which may not leave the event loop thread.
    pub print: crate::api::print::PrintState,
}

impl WindowManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, label: &str) -> Option<&WindowEntry> {
        for entry in &self.entries {
            if entry.label == label {
                return Some(entry);
            }
        }
        None
    }

    pub fn get_mut(&mut self, label: &str) -> Option<&mut WindowEntry> {
        for entry in &mut self.entries {
            if entry.label == label {
                return Some(entry);
            }
        }
        None
    }

    /// Look a window up, or explain which labels do exist.
    pub fn require(&self, label: &str) -> Result<&WindowEntry, ApiError> {
        self.get(label).ok_or_else(|| self.unknown(label))
    }

    pub fn require_mut(
        &mut self,
        label: &str,
    ) -> Result<&mut WindowEntry, ApiError> {
        // Asked first, and with a shared borrow, because the error lists the
        // open windows - which needs `self` again.
        if self.get(label).is_none() {
            return Err(self.unknown(label));
        }
        match self.get_mut(label) {
            Some(entry) => Ok(entry),
            None => Err(ApiError::new(
                crate::error::code::NOT_FOUND,
                format!("No window labelled `{label}`"),
            )),
        }
    }

    fn unknown(&self, label: &str) -> ApiError {
        ApiError::new(
            crate::error::code::NOT_FOUND,
            format!(
                "No window labelled `{label}`. Open windows: {}",
                self.labels().join(", ")
            ),
        )
    }

    pub fn by_id(&self, id: WindowId) -> Option<&WindowEntry> {
        for entry in &self.entries {
            if entry.id() == id {
                return Some(entry);
            }
        }
        None
    }

    pub fn by_id_mut(&mut self, id: WindowId) -> Option<&mut WindowEntry> {
        for entry in &mut self.entries {
            if entry.id() == id {
                return Some(entry);
            }
        }
        None
    }

    pub fn labels(&self) -> Vec<String> {
        let mut labels = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            labels.push(entry.label.clone());
        }
        labels
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn close(&mut self, label: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.label != label);
        self.entries.len() != before
    }

    /// Deliver to one window, or to all of them when `label` is `None`.
    pub fn deliver(&self, label: Option<&str>, outgoing: &Outgoing) {
        match label {
            Some(label) => {
                if let Some(entry) = self.get(label) {
                    entry.deliver(outgoing);
                }
            }
            None => {
                for entry in &self.entries {
                    entry.deliver(outgoing);
                }
            }
        }
    }

    /// Build a window and its webview, and take ownership of both.
    pub fn create(
        &mut self,
        target: &EventLoopWindowTarget<UserEvent>,
        rt: &Arc<Runtime>,
        label: &str,
        config: &WindowConfig,
        url: &str,
    ) -> Result<(), String> {
        if self.get(label).is_some() {
            return Err(format!("A window labelled `{label}` is already open"));
        }

        let window = build_window(rt, target, config)?;
        #[cfg(target_os = "windows")]
        settle_frame(&window, config);

        let bar = set_up_title_bar(&window, config);
        let origins = webview::Origins::new(rt);
        let look = Presentation {
            title_bar: bar.metrics,
            background: background_colour(config),
            scroll: config.scroll,
            corners: corner_radii(config),
        };
        let webview = build_webview(rt, &window, label, url, &origins, look)?;
        // Again, now the webview is attached. Putting the content view in
        // makes AppKit lay the title bar out, which undoes the placement above
        // - and nothing after that undoes it again, so this is the one that
        // holds. Electron builds its buttons proxy at the same point.
        fit_title_bar(&window, config, bar.platform, &bar.shape);
        let size = window.inner_size().to_logical::<f64>(window.scale_factor());

        self.entries.push(WindowEntry {
            label: label.to_string(),
            // Taken from the config, because these are what a restore puts
            // back: an entry that starts out remembering no limits forgets the
            // configured ones the first time the window is maximised.
            min_size: limit(config.min_width, config.min_height),
            max_size: limit(config.max_width, config.max_height),
            close_behavior: config.close_behavior,
            title_bar_style: config.title_bar_style,
            title_bar_height: config.title_bar_height,
            traffic_lights: traffic_lights(config),
            buttons_hidden: config.title_bar_buttons == TitleBarButtons::Hidden,
            native_title_bar: bar.native,
            platform_bar: bar.platform,
            title_bar_shape: bar.shape,
            title_bar_watch: bar.watch,
            decorations: config.decorations,
            animate_zoom: config.animate_zoom,
            corner_radii: corner_radii(config),
            restore_frame: None,
            focused: false,
            size,
            origins,
            webview,
            window,
        });
        Ok(())
    }
}

/// Make a new Windows window the size it asked for, with the limits it
/// asked for.
#[cfg(target_os = "windows")]
fn settle_frame(window: &Window, config: &WindowConfig) {
    // A frameless window opens a title bar shorter than it asked for. Windows
    // works the client area out for the first time while the window is being
    // created, before the window procedure that says this window has no frame
    // is reachable - so it takes a caption out of the client area, and nothing
    // puts it back. Asking for the frame to be recalculated now that the
    // procedure is in place is what makes the window the size the application
    // asked for.
    recalculate_frame(window);

    // The builder's size limits are only a clamp on the size the window opens
    // at here: tao never installs them as limits, so nothing stops the window
    // being dragged smaller than its `minWidth` afterwards. Setting them again
    // on the window that now exists is what puts them in force. The other
    // platforms already have them.
    if let Some(size) = limit(config.min_width, config.min_height) {
        window.set_min_inner_size(Some(size));
    }
    if let Some(size) = limit(config.max_width, config.max_height) {
        window.set_max_inner_size(Some(size));
    }
}

/// What `create` measured and set up for a new window's title bar.
struct TitleBarSetup {
    /// The platform's own bar, measured before anything grew it.
    platform: titlebar::Native,
    /// The bar as it is now, after the first shaping.
    native: titlebar::Native,
    shape: titlebar::Keeper,
    watch: titlebar::Watch,
    /// The room the bar leaves the page.
    metrics: titlebar::Metrics,
}

fn set_up_title_bar(window: &Window, config: &WindowConfig) -> TitleBarSetup {
    // Measured from the window that exists, not guessed from a constant - and
    // only when the application is the one drawing up there. Measured before
    // anything is moved, and kept: the numbers come off the window buttons
    // themselves.
    let buttons_hidden = config.title_bar_buttons == TitleBarButtons::Hidden;
    // Taken before anything grows the bar: it cannot be measured back off a
    // window whose title bar has already been made taller.
    let platform = titlebar::native(window);
    // Registered before the first shaping, so nothing AppKit does to the bar
    // between now and the window closing goes uncorrected.
    let shape = titlebar::Keeper::default();
    let watch = titlebar::keep(window, &shape);
    let height = fit_title_bar(window, config, platform, &shape);
    let native = titlebar::native(window);
    let metrics = match config.title_bar_style {
        TitleBarStyle::Hidden => {
            titlebar::metrics_for(native, height, !buttons_hidden)
        }
        TitleBarStyle::Default => titlebar::Metrics::none(),
    };
    TitleBarSetup {
        platform,
        native,
        shape,
        watch,
        metrics,
    }
}

/// Shape the title bar the way the config asks, and answer with the height
/// it became.
fn fit_title_bar(
    window: &Window,
    config: &WindowConfig,
    platform: titlebar::Native,
    shape: &titlebar::Keeper,
) -> f64 {
    let buttons_hidden = config.title_bar_buttons == TitleBarButtons::Hidden;
    let requested =
        if config.title_bar_style == TitleBarStyle::Hidden && !buttons_hidden {
            config.title_bar_height
        } else {
            None
        };
    titlebar::fit(window, requested, platform, traffic_lights(config), shape)
}

/// Where the config puts the traffic lights, if anywhere.
fn traffic_lights(config: &WindowConfig) -> Option<(f64, Option<f64>)> {
    match config.traffic_light_position {
        Some(position) => Some((position.x, position.y)),
        None => None,
    }
}

/// The background colour the config names, if it names one that parses.
fn background_colour(config: &WindowConfig) -> Option<(u8, u8, u8, u8)> {
    match config.background_color.as_deref() {
        Some(colour) => crate::config::parse_color(colour),
        None => None,
    }
}

/// macOS: show or hide the title text in the bar.
#[cfg(target_os = "macos")]
fn set_title_visible(window: &Window, visible: bool) {
    use objc2_app_kit::{NSWindow, NSWindowTitleVisibility};
    use tao::platform::macos::WindowExtMacOS;

    let pointer = window.ns_window() as *mut NSWindow;
    if pointer.is_null() {
        return;
    }
    // Safety: the pointer belongs to `window`, which outlives this call, and
    // this runs on the event loop thread.
    let ns: &NSWindow = unsafe { &*pointer };
    let visibility = if visible {
        NSWindowTitleVisibility::Visible
    } else {
        NSWindowTitleVisibility::Hidden
    };
    ns.setTitleVisibility(visibility);
}

/// The URL a window should load: the dev server in development, the custom
/// protocol otherwise. `path` is relative to the application root.
pub fn resolve_url(rt: &Runtime, path: Option<&str>) -> String {
    let path = match path {
        Some(path) => path.trim_start_matches('/'),
        None => "index.html",
    };
    let path = if path.is_empty() { "index.html" } else { path };

    match &rt.config.dev {
        Some(dev) => format!("{}{path}", ensure_trailing_slash(&dev.url)),
        None => webview::app_url(path),
    }
}

fn ensure_trailing_slash(url: &str) -> String {
    if url.ends_with('/') {
        url.to_string()
    } else {
        format!("{url}/")
    }
}

/// A size limit is only a limit if both dimensions are given: tao takes one
/// size, not a width and a height that can be constrained separately.
fn limit(width: Option<f64>, height: Option<f64>) -> Option<LogicalSize<f64>> {
    match (width, height) {
        (Some(width), Some(height)) => Some(LogicalSize::new(width, height)),
        _ => None,
    }
}

fn build_window(
    rt: &Runtime,
    target: &EventLoopWindowTarget<UserEvent>,
    config: &WindowConfig,
) -> Result<Window, String> {
    let title = match &config.title {
        Some(title) => title.clone(),
        None => rt.config.app.name.clone(),
    };

    let decorations = has_decorations(config);

    let mut builder = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(config.width, config.height))
        .with_resizable(config.resizable)
        .with_maximized(config.maximized)
        .with_decorations(decorations)
        .with_transparent(config.transparent)
        .with_always_on_top(config.always_on_top)
        // Shown once the webview exists, so the first frame is the
        // application rather than a white rectangle.
        .with_visible(false);

    if let Some(size) = limit(config.min_width, config.min_height) {
        builder = builder.with_min_inner_size(size);
    }
    if let Some(size) = limit(config.max_width, config.max_height) {
        builder = builder.with_max_inner_size(size);
    }
    if let (Some(x), Some(y)) = (config.x, config.y) {
        builder = builder.with_position(LogicalPosition::new(x, y));
    }
    if config.fullscreen {
        builder = builder.with_fullscreen(Some(Fullscreen::Borderless(None)));
    }

    // A window that names its own corners gives up the shadow Windows draws
    // behind a frameless one. That shadow is not painted, it is a margin: an
    // invisible border around the window that the shape would have to include
    // to keep the window resizable by its edges, and anything inside the shape
    // is painted - so keeping it would trade a rounded corner for a grey band
    // down every side. Without it the window ends where it appears to end, and
    // tao hit-tests the resize border inside it instead.
    #[cfg(target_os = "windows")]
    if corner_radii(config).is_some() {
        use tao::platform::windows::WindowBuilderExtWindows;
        builder = builder.with_undecorated_shadow(false);
    }

    #[cfg(target_os = "macos")]
    if config.title_bar_style == TitleBarStyle::Hidden {
        builder = hide_title_bar(builder, config);
    }

    if let Some(icon) = window_icon(rt) {
        builder = builder.with_window_icon(Some(icon));
    }

    // The window's own background, which is what shows while the web view is
    // still catching up with a resize - the page has not painted that strip
    // yet, so the colour under it is the one on screen. wry paints the *view*;
    // this is the window beneath it, and both want the same colour.
    let colour = if config.transparent {
        None
    } else {
        background_colour(config)
    };
    let builder = match colour {
        Some(colour) => builder.with_background_color(colour),
        None => builder,
    };

    let window = builder
        .build(target)
        .map_err(|e| format!("Could not open a window: {e}"))?;

    // An explicit position wins over centring.
    if config.center && config.x.is_none() && config.y.is_none() {
        center(&window);
    }
    if config.visible {
        window.set_visible(true);
    }

    Ok(window)
}

/// macOS: no bar, but keep the buttons.
///
/// The three together are what that means: the content view runs the full
/// height of the window, the bar itself is transparent, and the title text is
/// gone.
#[cfg(target_os = "macos")]
fn hide_title_bar(
    builder: WindowBuilder,
    config: &WindowConfig,
) -> WindowBuilder {
    use tao::platform::macos::WindowBuilderExtMacOS;

    // Deliberately not `with_traffic_light_inset`. tao has its own version of
    // this and re-applies it from the content view's `drawRect:` - a hook that
    // never fires here, because the content view is the web view. Leaving it
    // set would put a second actor on the same three buttons for no benefit;
    // `chrome::titlebar` owns them.
    builder
        .with_titlebar_buttons_hidden(
            config.title_bar_buttons == TitleBarButtons::Hidden,
        )
        .with_fullsize_content_view(true)
        .with_titlebar_transparent(true)
        .with_title_hidden(true)
}

/// The window and taskbar icon.
///
/// macOS reads its icon from the application bundle, so this does nothing
/// there - but a Windows or Linux window without one gets a blank square.
fn window_icon(rt: &Runtime) -> Option<tao::window::Icon> {
    let path = rt.config.app.icon.as_ref()?;
    let resolved = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        rt.resource_dir.join(path)
    };

    match crate::chrome::icon::load_png(&resolved) {
        Ok(image) => match tao::window::Icon::from_rgba(
            image.bytes,
            image.width,
            image.height,
        ) {
            Ok(icon) => Some(icon),
            Err(_) => None,
        },
        Err(error) => {
            // A missing icon is cosmetic; refusing to open the window is not.
            eprintln!(
                "vantail: could not load the window icon: {}",
                error.message
            );
            None
        }
    }
}

pub fn center(window: &Window) {
    let Some(monitor) = window.current_monitor() else {
        return;
    };
    let scale = window.scale_factor();
    let screen = monitor.size().to_logical::<f64>(scale);
    let origin = monitor.position().to_logical::<f64>(scale);
    let size = window.outer_size().to_logical::<f64>(scale);

    window.set_outer_position(LogicalPosition::new(
        origin.x + (screen.width - size.width) / 2.0,
        origin.y + (screen.height - size.height) / 2.0,
    ));
}

/// What a webview is told about its own presentation.
///
/// Grouped because they travel together and are all decided by the window's
/// config: the room the title bar left, what shows before the first paint,
/// and whether the page scrolls as a document at all.
struct Presentation {
    title_bar: crate::chrome::titlebar::Metrics,
    background: Option<(u8, u8, u8, u8)>,
    scroll: bool,
    /// The four radii, or `None` for the platform's own corners.
    corners: Option<crate::config::Radii>,
}

fn build_webview(
    rt: &Arc<Runtime>,
    window: &Window,
    label: &str,
    url: &str,
    origins: &webview::Origins,
    look: Presentation,
) -> Result<WebView, String> {
    let resources = webview::Resources::new(&rt.resource_dir);
    let devtools = match rt.config.devtools {
        Some(devtools) => devtools,
        None => rt.is_dev(),
    };
    let calls_proxy = rt.proxy();
    let load_proxy = rt.proxy();
    let source = label.to_string();
    let loaded_label = label.to_string();
    let popup_label = label.to_string();
    let callers = origins.clone();
    let popups = origins.clone();

    let builder = WebViewBuilder::new()
        .with_initialization_script(webview::init_script(
            rt,
            label,
            origins,
            look.title_bar,
            look.scroll,
        ))
        .with_devtools(devtools)
        // A desktop app's background window is not a browser tab that nobody
        // is looking at: it may be doing work on purpose, and a window that
        // opens unfocused still has to finish loading. Left at the default,
        // a window created while the app is not frontmost can sit suspended.
        .with_background_throttling(wry::BackgroundThrottlingPolicy::Disabled)
        .with_transparent(rt.config.window.transparent)
        .with_custom_protocol(
            webview::SCHEME.to_string(),
            move |_id, request| resources.serve(&request),
        )
        .with_drag_drop_handler({
            let rt = Arc::clone(rt);
            let label = label.to_string();
            move |event| drag_drop(&rt, &label, event)
        })
        .with_ipc_handler(move |request: wry::http::Request<String>| {
            forward_call(&calls_proxy, &callers, &source, request);
        })
        .with_new_window_req_handler(move |url, _features| {
            refuse_new_window(&popups, &popup_label, &url)
        })
        .with_on_page_load_handler(move |event, _url| {
            announce_loaded(&load_proxy, &loaded_label, event);
        })
        .with_url(url);

    // Only where the window is not transparent: a colour behind a window meant
    // to show what is behind it is not a background, it is the end of the
    // effect.
    let colour = if rt.config.window.transparent {
        None
    } else {
        look.background
    };
    let builder = match colour {
        Some(colour) => builder.with_background_color(colour),
        None => builder,
    };

    let webview = attach(builder, window)?;
    round_corners(window, &webview, look.corners, look.background);
    Ok(webview)
}

/// A message from a page in window `source`, passed on to the router as a
/// call - if the page is one of the application's own.
fn forward_call(
    proxy: &EventLoopProxy<UserEvent>,
    callers: &webview::Origins,
    source: &str,
    request: wry::http::Request<String>,
) {
    // wry reports the page that sent the message. On macOS and Windows that
    // is the frame itself, so a page from anywhere else never reaches the
    // router, whatever permissions the application holds. WebKitGTK has no
    // frame on the message and reports the top-level document instead, so on
    // Linux this can only prove the window is on the application's own page -
    // see the caveat in docs/permissions.md. A refused message is not
    // answered either: the reply could only go back to the page that sent it.
    let sender = request.uri().to_string();
    if !callers.allows(&sender) {
        eprintln!(
            "vantail: ignored a native call from {sender} in window `{source}`; \
             only the application's own pages can use the native API"
        );
        return;
    }
    let body = request.into_body();
    // The label is stamped on here rather than sent by JavaScript, so a window
    // cannot claim to be a different one.
    let message = match serde_json::from_str::<Request>(&body) {
        Ok(request) => UserEvent::Request {
            window: source.to_string(),
            request,
        },
        Err(error) => UserEvent::Outgoing {
            window: Some(source.to_string()),
            outgoing: crate::ipc::malformed(format!(
                "Could not parse an IPC message: {error}"
            )),
        },
    };
    // A closed event loop means we are shutting down; the message has nowhere
    // useful to go.
    let _ = proxy.send_event(message);
}

/// `target="_blank"` and `window.open` would otherwise get a bare window of
/// the platform's making: no bridge, no title, no way for the application to
/// manage it. A web page or a mail link goes to the user's browser or mail
/// client instead, where it has an address bar; anything else is refused. A
/// window of the application's own is `createWindow`.
fn refuse_new_window(
    popups: &webview::Origins,
    label: &str,
    url: &str,
) -> wry::NewWindowResponse {
    if !popups.allows(url) && webview::opens_externally(url) {
        webview::open_externally(url);
    } else {
        eprintln!(
            "vantail: window `{label}` tried to open {url} in a new window; \
             use `createWindow` for a window of the application's own"
        );
    }
    wry::NewWindowResponse::Deny
}

/// A window exists before its page does. Announcing readiness is what lets
/// `createWindow` resolve at a point where the new window can actually
/// receive a message.
fn announce_loaded(
    proxy: &EventLoopProxy<UserEvent>,
    label: &str,
    event: wry::PageLoadEvent,
) {
    if !matches!(event, wry::PageLoadEvent::Finished) {
        return;
    }
    let _ = proxy.send_event(UserEvent::Outgoing {
        window: None,
        outgoing: Outgoing::Event(crate::ipc::Event::new(
            "window.ready",
            serde_json::json!({ "label": label }),
        )),
    });
}

/// Clip the window to its corner radii.
///
/// macOS clips a layer. One radius on all four corners is a `cornerRadius`,
/// which the platform draws itself and keeps right through a resize for free.
/// Four different radii is not something a layer can express, so that case
/// gets a shape mask - a path the runtime builds and has to rebuild whenever
/// the window changes size, which is why `reshape_corners` exists.
///
/// Windows has no layer to ask. What it has is a window region: a shape the
/// window is clipped to, which is fixed geometry and so has to be rebuilt on
/// every resize whatever the radii are. It is also the only way to draw a
/// corner the platform does not already draw - `DWMWA_WINDOW_CORNER_PREFERENCE`
/// offers Windows' own radius or none, not a radius of your choosing, and
/// nothing at all per corner.
///
/// The page is clipped either way, so content cannot spill past a corner.
/// Linux is still to come; the radii are read on every platform so they are
/// not dead code where nothing acts on them.
fn round_corners(
    window: &Window,
    webview: &WebView,
    radii: Option<crate::config::Radii>,
    background: Option<(u8, u8, u8, u8)>,
) {
    let Some(radii) = radii else {
        return;
    };

    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;

        // The shape goes on the layer here, and the layer is reached through
        // the web view rather than the window.
        let _ = window;

        // Safety: the web view's window is live for this call, which runs on
        // the event loop's thread, the main one. `layer` is checked for null
        // before anything is sent to it, which also makes it the live layer
        // `apply_shape` needs, and the colour is released only once the layer
        // holds its own reference.
        unsafe {
            let ns_window = webview.ns_window();
            let Some(content) = ns_window.contentView() else {
                return;
            };
            let _: () = objc2::msg_send![&*content, setWantsLayer: true];
            let layer: *mut objc2::runtime::AnyObject =
                objc2::msg_send![&*content, layer];
            if layer.is_null() {
                return;
            }

            let _: () = objc2::msg_send![layer, setMasksToBounds: true];

            // A window given a background colour is opaque, and paints that
            // colour across its whole square frame - behind the rounded
            // content view, filling the corners back in. So the colour moves
            // to the layer that is actually clipped, which keeps what it was
            // for: something to look at before the page has painted.
            if let Some((red, green, blue, alpha)) = background {
                let clear: *mut objc2::runtime::AnyObject =
                    objc2::msg_send![objc2::class!(NSColor), clearColor];
                let _: () = objc2::msg_send![&*ns_window, setOpaque: false];
                let _: () =
                    objc2::msg_send![&*ns_window, setBackgroundColor: clear];

                let colour = CGColorCreateGenericRGB(
                    f64::from(red) / 255.0,
                    f64::from(green) / 255.0,
                    f64::from(blue) / 255.0,
                    f64::from(alpha) / 255.0,
                );
                let _: () = objc2::msg_send![layer, setBackgroundColor: colour];
                CGColorRelease(colour);
            }

            if let Some(radius) = radii.uniform() {
                let _: () = objc2::msg_send![layer, setCornerRadius: radius];
                let no_mask = std::ptr::null::<objc2::runtime::AnyObject>();
                let _: () = objc2::msg_send![layer, setMask: no_mask];
                return;
            }

            // A layer has one `cornerRadius`, so four different ones are drawn
            // by masking with a path instead.
            let _: () = objc2::msg_send![layer, setCornerRadius: 0.0f64];
            apply_shape(layer, radii);
        }
    }

    #[cfg(target_os = "windows")]
    {
        // Nothing to do with the background colour here: on Windows it is the
        // webview's own, painted inside the client area, and the region clips
        // that along with everything else.
        let _ = (webview, background);
        apply_region(window, radii);
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = (window, webview, radii, background);
}

/// Clip a window to a rounded rectangle of four independent radii.
///
/// Two things have to be true at once. The corners have to be cut out of the
/// *visible* window, which is not the window rect: a frameless window keeps an
/// invisible resize border around itself, and rounding the window rect would
/// put the curve out in that margin where nothing is drawn. And the border
/// itself has to stay inside the region, because a region is not only a shape,
/// it is where the window hears the mouse - clip the margin away and the
/// window can no longer be resized by dragging its edges.
///
/// So the region is the whole window rect with four notches taken out of it,
/// each one placed at a corner of the visible rectangle.
#[cfg(target_os = "windows")]
fn apply_region(window: &Window, radii: crate::config::Radii) {
    use tao::platform::windows::WindowExtWindows;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{DeleteObject, SetWindowRgn};

    let hwnd = HWND(window.hwnd() as *mut std::ffi::c_void);
    prefer_square_corners(hwnd);

    let Some(outer) = window_rect(hwnd) else {
        return;
    };
    let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
    if width <= 0 || height <= 0 {
        return;
    }

    // A maximised window has no corners to round - the platform squares its
    // own off, and a curve there would show the desktop through the corner of
    // a window that is meant to be filling the screen.
    if window.is_maximized() {
        // Safety: `hwnd` is the handle of a live window, used on the thread
        // that owns it.
        let _ = unsafe { SetWindowRgn(hwnd, None, true) };
        return;
    }

    let Some(visible) = visible_rect(hwnd, &outer) else {
        return;
    };
    let region =
        notched_region(width, height, &visible, radii, window.scale_factor());

    // The window owns the region from here: it must not be deleted, and the
    // next call replaces it.
    //
    // Safety: `hwnd` is the handle of a live window, used on the thread that
    // owns it, and `region` was made for it above and is deleted only if the
    // window does not take it.
    unsafe {
        if SetWindowRgn(hwnd, Some(region), true) == 0 {
            let _ = DeleteObject(region.into());
        }
    }
}

/// Windows 11 rounds a window's corners itself, and would round the ones the
/// region leaves square. Asking for none of that is what makes the region the
/// whole of the shape. Older Windows does not know the attribute and says so,
/// which is not a failure worth reporting.
#[cfg(target_os = "windows")]
fn prefer_square_corners(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
        DwmSetWindowAttribute,
    };

    let preference = DWMWCP_DONOTROUND;
    // Safety: `hwnd` is the handle of a live window, and the attribute is read
    // from a local that outlives the call, with its size beside it.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::addr_of!(preference).cast(),
            std::mem::size_of_val(&preference) as u32,
        )
    };
}

/// The window rect, resize margin and all, in screen coordinates.
#[cfg(target_os = "windows")]
fn window_rect(
    hwnd: windows::Win32::Foundation::HWND,
) -> Option<windows::Win32::Foundation::RECT> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let mut outer = RECT::default();
    // Safety: `hwnd` is the handle of a live window, and `outer` is a local
    // for the call to fill.
    let measured = unsafe { GetWindowRect(hwnd, &mut outer) };
    if measured.is_err() {
        return None;
    }
    Some(outer)
}

/// Where the window is actually drawn, inside the window rect, measured from
/// the window rect's top left corner.
///
/// The margin around it is the invisible resize border a frameless window
/// keeps, whatever this window's `WM_NCCALCSIZE` left of it, so it is measured
/// rather than worked out from the styles. The client rect is what answers:
/// DWM's own frame bounds are only right once the window is composited, and
/// stop being right the moment a region is set.
#[cfg(target_os = "windows")]
fn visible_rect(
    hwnd: windows::Win32::Foundation::HWND,
    outer: &windows::Win32::Foundation::RECT,
) -> Option<windows::Win32::Foundation::RECT> {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

    let mut client = RECT::default();
    let mut origin = POINT::default();
    // Safety: `hwnd` is the handle of a live window, and both out-parameters
    // are locals for the calls to fill.
    let measured = unsafe {
        GetClientRect(hwnd, &mut client).is_ok()
            && ClientToScreen(hwnd, &mut origin).as_bool()
    };
    if !measured {
        return None;
    }

    let left = origin.x - outer.left;
    let top = origin.y - outer.top;
    Some(RECT {
        left,
        top,
        right: left + (client.right - client.left),
        bottom: top + (client.bottom - client.top),
    })
}

/// The whole window, resize margin included, then a bite out of each corner
/// of the visible rectangle.
#[cfg(target_os = "windows")]
fn notched_region(
    width: i32,
    height: i32,
    visible: &windows::Win32::Foundation::RECT,
    radii: crate::config::Radii,
    scale: f64,
) -> windows::Win32::Graphics::Gdi::HRGN {
    let (left, top, right, bottom) =
        (visible.left, visible.top, visible.right, visible.bottom);

    // The radii are logical pixels, as everything in the config is, and a
    // region is physical ones.
    let cap = f64::from((right - left).min(bottom - top)) / 2.0;
    let radius = |r: f64| (r * scale).min(cap).round() as i32;

    let region = rect_rgn(0, 0, width, height);
    let corners = [
        (radius(radii.top_left), left, top, 1, 1),
        (radius(radii.top_right), right, top, -1, 1),
        (radius(radii.bottom_left), left, bottom, 1, -1),
        (radius(radii.bottom_right), right, bottom, -1, -1),
    ];
    for (r, x, y, dx, dy) in corners {
        if r > 0 {
            notch(region, r, x, y, dx, dy);
        }
    }
    region
}

/// Take one corner's bite out of `region`: the corner's own square, and the
/// disc that fills the part of it the window keeps. Both are described from
/// the corner outwards, so the same arithmetic does all four.
#[cfg(target_os = "windows")]
fn notch(
    region: windows::Win32::Graphics::Gdi::HRGN,
    r: i32,
    x: i32,
    y: i32,
    dx: i32,
    dy: i32,
) {
    use windows::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, RGN_AND,
        RGN_DIFF, RGN_OR,
    };

    let square = rect_rgn(x, y, x + dx * r, y + dy * r);
    // Safety: every region made here is deleted before this returns. `region`
    // is the caller's, and is only combined into.
    unsafe {
        let disc = CreateRoundRectRgn(
            (x).min(x + dx * 2 * r),
            (y).min(y + dy * 2 * r),
            (x).max(x + dx * 2 * r) + 1,
            (y).max(y + dy * 2 * r) + 1,
            2 * r,
            2 * r,
        );
        let keep = CreateRectRgn(0, 0, 0, 0);
        let _ = CombineRgn(Some(keep), Some(square), Some(disc), RGN_AND);
        let _ = CombineRgn(Some(region), Some(region), Some(square), RGN_DIFF);
        let _ = CombineRgn(Some(region), Some(region), Some(keep), RGN_OR);
        let _ = DeleteObject(square.into());
        let _ = DeleteObject(disc.into());
        let _ = DeleteObject(keep.into());
    }
}

/// A rectangle region from two corners in any order, which is how the corner
/// arithmetic above hands them over.
#[cfg(target_os = "windows")]
fn rect_rgn(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
) -> windows::Win32::Graphics::Gdi::HRGN {
    use windows::Win32::Graphics::Gdi::CreateRectRgn;
    // Safety: `CreateRectRgn` takes only integers, so there is nothing to
    // uphold. The region it returns is the caller's to hand over or delete.
    unsafe {
        CreateRectRgn(x1.min(x2), y1.min(y2), x1.max(x2) + 1, y1.max(y2) + 1)
    }
}

/// Mask a layer with a rounded-rectangle path of four independent radii.
///
/// Rebuilt from the layer's current bounds every time, because a path is fixed
/// geometry: unlike `cornerRadius` it does not follow the layer when the
/// window resizes.
///
/// # Safety
///
/// `layer` must be a live `CALayer`, and this must run on the main thread.
#[cfg(target_os = "macos")]
unsafe fn apply_shape(
    layer: *mut objc2::runtime::AnyObject,
    radii: crate::config::Radii,
) {
    use objc2_foundation::NSRect;

    // Safety: `layer` is a live `CALayer`, as the caller guarantees.
    let bounds: NSRect = unsafe { objc2::msg_send![layer, bounds] };
    let (w, h) = (bounds.size.width, bounds.size.height);
    if w <= 0.0 || h <= 0.0 {
        return;
    }

    // No corner may eat more than half an edge, or the arcs cross over.
    let cap = (w.min(h)) / 2.0;
    let tl = radii.top_left.min(cap);
    let tr = radii.top_right.min(cap);
    let bl = radii.bottom_left.min(cap);
    let br = radii.bottom_right.min(cap);

    // Safety: `path` is checked for null, and released only after the shape
    // layer has taken its own reference. `shape` comes from its class's own
    // constructor, and `layer` is live, as the caller guarantees.
    unsafe {
        let path = CGPathCreateMutable();
        if path.is_null() {
            return;
        }

        // Core Graphics puts the origin at the bottom left, so `h` is the top.
        let nil = std::ptr::null();
        CGPathMoveToPoint(path, nil, bl, 0.0);
        CGPathAddLineToPoint(path, nil, w - br, 0.0);
        CGPathAddArcToPoint(path, nil, w, 0.0, w, br, br);
        CGPathAddLineToPoint(path, nil, w, h - tr);
        CGPathAddArcToPoint(path, nil, w, h, w - tr, h, tr);
        CGPathAddLineToPoint(path, nil, tl, h);
        CGPathAddArcToPoint(path, nil, 0.0, h, 0.0, h - tl, tl);
        CGPathAddLineToPoint(path, nil, 0.0, bl);
        CGPathAddArcToPoint(path, nil, 0.0, 0.0, bl, 0.0, bl);
        CGPathCloseSubpath(path);

        let shape: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(CAShapeLayer), layer];
        let _: () = objc2::msg_send![shape, setPath: path];
        let _: () = objc2::msg_send![shape, setFrame: bounds];
        let _: () = objc2::msg_send![layer, setMask: shape];

        CGPathRelease(path);
    }
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPathCreateMutable() -> *mut std::ffi::c_void;
    fn CGPathMoveToPoint(
        path: *mut std::ffi::c_void,
        m: *const std::ffi::c_void,
        x: f64,
        y: f64,
    );
    fn CGPathAddLineToPoint(
        path: *mut std::ffi::c_void,
        m: *const std::ffi::c_void,
        x: f64,
        y: f64,
    );
    fn CGPathAddArcToPoint(
        path: *mut std::ffi::c_void,
        m: *const std::ffi::c_void,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        radius: f64,
    );
    fn CGPathCloseSubpath(path: *mut std::ffi::c_void);
    fn CGPathRelease(path: *mut std::ffi::c_void);
    fn CGColorCreateGenericRGB(
        r: f64,
        g: f64,
        b: f64,
        a: f64,
    ) -> *mut std::ffi::c_void;
    fn CGColorRelease(colour: *mut std::ffi::c_void);
}

/// Ask Windows to work out the non-client area again, keeping the window
/// where and what size it is.
///
/// The outer rectangle is right from the moment the window is created; what is
/// wrong is how much of it Windows believes is frame. This is the only way to
/// make it ask again.
#[cfg(target_os = "windows")]
fn recalculate_frame(window: &Window) {
    use tao::platform::windows::WindowExtWindows;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SetWindowPos,
    };

    let hwnd = HWND(window.hwnd() as *mut std::ffi::c_void);
    // Safety: the handle belongs to the window we were handed, and this runs
    // on the thread that owns it.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE
                | SWP_NOSIZE
                | SWP_NOZORDER
                | SWP_NOACTIVATE
                | SWP_FRAMECHANGED,
        );
    }
}

/// The corners this window asks the runtime to draw, if any.
///
/// A framed window already has the platform's corners; rounding the content
/// inside them leaves a notch where the two shapes disagree, so the setting
/// only applies without a frame.
fn corner_radii(
    config: &crate::config::WindowConfig,
) -> Option<crate::config::Radii> {
    if has_decorations(config) {
        return None;
    }
    match config.border_radius {
        Some(radius) => radius.radii(),
        None => None,
    }
}

/// Whether the window keeps a frame of its own.
///
/// A hidden title bar has no bar to decorate. On macOS the decorations stay
/// on - that is what keeps the traffic lights, and the bar itself is removed
/// by the platform-specific calls elsewhere. Everywhere else the only way to
/// lose the bar is to lose the frame with it.
fn has_decorations(config: &crate::config::WindowConfig) -> bool {
    let hidden = config.title_bar_style == TitleBarStyle::Hidden;
    if hidden && !cfg!(target_os = "macos") {
        false
    } else {
        config.decorations
    }
}

/// Put the webview inside the window.
///
/// Everywhere else this takes the window itself. On Linux it has to be the
/// GTK container tao puts inside it: building from the window uses the X11
/// handle, which does not exist under Wayland - where it fails with "the
/// underlying handle is not available" and no window ever appears.
#[cfg(not(target_os = "linux"))]
fn attach(
    builder: WebViewBuilder<'_>,
    window: &Window,
) -> Result<WebView, String> {
    builder
        .build(window)
        .map_err(|e| format!("Could not create the webview: {e}"))
}

#[cfg(target_os = "linux")]
fn attach(
    builder: WebViewBuilder<'_>,
    window: &Window,
) -> Result<WebView, String> {
    use tao::platform::unix::WindowExtUnix;
    use wry::WebViewBuilderExtUnix;

    // tao puts a vertical box in every window it makes; this is that box.
    let container = window
        .default_vbox()
        .ok_or("The window has no GTK container to put a webview in")?;

    builder
        .build_gtk(container)
        .map_err(|e| format!("Could not create the webview: {e}"))
}

fn path_strings(paths: &[std::path::PathBuf]) -> Vec<String> {
    let mut strings = Vec::with_capacity(paths.len());
    for path in paths {
        strings.push(path.to_string_lossy().into_owned());
    }
    strings
}

/// Report a drag onto a window, and make what it carries openable.
///
/// Returning `true` means the runtime handled it and the page never sees the
/// drop; returning `false` lets WebKit do what it always did, which is deliver
/// HTML5 drag events carrying file *contents* but no paths. So an application
/// that has not asked for `dragDrop` keeps exactly the behaviour it had.
fn drag_drop(
    rt: &Arc<Runtime>,
    label: &str,
    event: wry::DragDropEvent,
) -> bool {
    if !rt.permissions.drag_drop {
        return false;
    }

    let (name, payload) = match event {
        wry::DragDropEvent::Enter { paths, position } => (
            "drop.entered",
            serde_json::json!({
                "paths": path_strings(&paths),
                "position": { "x": position.0, "y": position.1 },
            }),
        ),

        wry::DragDropEvent::Drop { paths, position } => {
            // The paths are useless unless they can be opened, and dropping a
            // file is the user choosing it exactly as a dialog is.
            for path in &paths {
                rt.permissions.grant_from_drop(path);
            }
            (
                "drop.dropped",
                serde_json::json!({
                    "paths": path_strings(&paths),
                    "position": { "x": position.0, "y": position.1 },
                }),
            )
        }

        wry::DragDropEvent::Leave => ("drop.left", serde_json::json!({})),

        // Fires continuously while the pointer moves. A page that wants hover
        // feedback has CSS and its own dragover for it.
        _ => return true,
    };

    rt.send(
        Some(label.to_string()),
        Outgoing::Event(crate::ipc::Event::new(name, payload)),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(value: serde_json::Value) -> WindowConfig {
        serde_json::from_value(value).expect("a window config should load")
    }

    #[test]
    fn a_framed_window_keeps_the_platforms_own_corners() {
        assert!(
            corner_radii(&window(serde_json::json!({ "borderRadius": 12 })))
                .is_none(),
            "a window with a frame has corners already; rounding inside them notches"
        );
    }

    #[test]
    fn a_frameless_window_gets_the_corners_it_names() {
        let radii = corner_radii(&window(serde_json::json!({
            "decorations": false,
            "borderRadius": { "topLeft": 20, "bottomRight": 4 },
        })))
        .expect("a frameless window rounds");

        assert_eq!(radii.top_left, 20.0);
        assert_eq!(radii.bottom_right, 4.0);
        assert_eq!(radii.top_right, 0.0, "anything left out is square");
    }

    #[test]
    fn a_hidden_title_bar_is_frameless_everywhere_but_macos() {
        let config = window(serde_json::json!({
            "titleBarStyle": "hidden",
            "borderRadius": 12,
        }));

        // macOS hides the bar and keeps the frame - that is what keeps the
        // traffic lights - so there the platform's corners are still in force.
        assert_eq!(
            corner_radii(&config).is_some(),
            !cfg!(target_os = "macos"),
            "a hidden title bar is a frame on macOS and no frame anywhere else"
        );
    }

    #[test]
    fn a_size_limit_needs_both_dimensions() {
        assert!(limit(Some(400.0), Some(300.0)).is_some());
        assert!(
            limit(Some(400.0), None).is_none(),
            "tao takes a size, not a width that can be constrained on its own"
        );
        assert!(limit(None, Some(300.0)).is_none());
        assert!(limit(None, None).is_none());
    }
}
