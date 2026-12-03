//! Burrow's icons: 24-unit outline glyphs (1.8 stroke, round joins) tinted
//! with `.color()`, plus the app logo in its own colours.

use rune::Icon;

macro_rules! outline {
    ($name:ident, $id:literal, $body:literal) => {
        pub static $name: Icon = Icon {
            name: concat!("burrow-", $id),
            view: 24.0,
            body: concat!(
                r#"<g fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</g>"
            ),
        };
    };
}

outline!(
    SEND,
    "send",
    r#"<path d="M12 19V5.5"/><path d="M6.5 11 12 5.5l5.5 5.5"/>"#
);
outline!(
    BRANCH,
    "branch",
    r#"<circle cx="6" cy="5.5" r="2.2"/><circle cx="18" cy="5.5" r="2.2"/><circle cx="12" cy="18.5" r="2.2"/><path d="M6 7.7v.8a3 3 0 0 0 3 3h6a3 3 0 0 0 3-3v-.8M12 11.5v4.8"/>"#
);
outline!(
    COMMENT,
    "comment",
    r#"<path d="M5 6.5A2 2 0 0 1 7 4.5h10a2 2 0 0 1 2 2v7.5a2 2 0 0 1-2 2h-6.5L6.5 19.5v-3.5H7a2 2 0 0 1-2-2z"/><path d="M8.5 9h7M8.5 12h4.5"/>"#
);
outline!(
    SERVER,
    "server",
    r#"<rect x="4" y="4.5" width="16" height="6" rx="1.6"/><rect x="4" y="13.5" width="16" height="6" rx="1.6"/><path d="M7.5 7.5h.01M7.5 16.5h.01M11 7.5h5.5M11 16.5h5.5"/>"#
);
outline!(
    OVERVIEW,
    "overview",
    r#"<rect x="4" y="4.5" width="7" height="8.5" rx="1.6"/><rect x="4" y="16" width="7" height="3.5" rx="1.4"/><rect x="14" y="4.5" width="6" height="3.5" rx="1.4"/><rect x="14" y="11" width="6" height="8.5" rx="1.6"/>"#
);
outline!(
    TOPIC,
    "topic",
    r#"<path d="M4.5 5.5A1 1 0 0 1 5.5 4.5h6.2l8 8a1.5 1.5 0 0 1 0 2.1l-5.1 5.1a1.5 1.5 0 0 1-2.1 0l-8-8z"/><circle cx="8.7" cy="8.7" r="1.1"/>"#
);
outline!(MORE, "more", r#"<path d="M6 12h.01M12 12h.01M18 12h.01"/>"#);
outline!(PLUS, "plus", r#"<path d="M12 5.5v13M5.5 12h13"/>"#);
outline!(
    PAPERCLIP,
    "paperclip",
    r#"<path d="M19.5 11.3 12 18.8a4.8 4.8 0 0 1-6.8-6.8l7.9-7.9a3.2 3.2 0 0 1 4.5 4.5l-7.9 7.9a1.6 1.6 0 0 1-2.3-2.3l7.3-7.3"/>"#
);
outline!(
    MIC,
    "mic",
    r#"<rect x="9" y="3.5" width="6" height="11" rx="3"/><path d="M5.8 11.2a6.2 6.2 0 0 0 12.4 0M12 17.4v3.1"/>"#
);
outline!(
    SLIDERS,
    "sliders",
    r#"<path d="M4.5 7.5h9M17.5 7.5h2M4.5 16.5h3M11.5 16.5h8"/><circle cx="15.5" cy="7.5" r="2"/><circle cx="9.5" cy="16.5" r="2"/>"#
);
outline!(
    CODE,
    "code",
    r#"<path d="m8 7.5-4.5 4.5L8 16.5M16 7.5l4.5 4.5-4.5 4.5M13.6 5.5l-3.2 13"/>"#
);
outline!(
    SEARCH,
    "search",
    r#"<circle cx="11" cy="11" r="6"/><path d="m19.5 19.5-4.2-4.2"/>"#
);
outline!(
    FOLDER,
    "folder",
    r#"<path d="M3.5 7.5a2 2 0 0 1 2-2h3.8l2 2.2h7.2a2 2 0 0 1 2 2v7.8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/>"#
);
outline!(
    ARROW_LEFT,
    "arrow-left",
    r#"<path d="M19 12H5.5"/><path d="M11 6.5 5.5 12l5.5 5.5"/>"#
);
outline!(
    CHEVRON_RIGHT,
    "chevron-right",
    r#"<path d="m9.5 6.5 5.5 5.5-5.5 5.5"/>"#
);
outline!(
    CHEVRON_DOWN,
    "chevron-down",
    r#"<path d="m6.5 9.5 5.5 5.5 5.5-5.5"/>"#
);
outline!(
    MAXIMIZE,
    "maximize",
    r#"<path d="M14 4.5h5.5V10M10 19.5H4.5V14M19.5 4.5l-6 6M4.5 19.5l6-6"/>"#
);
outline!(
    MINIMIZE,
    "minimize",
    r#"<path d="M14.5 4.5v5h5M9.5 19.5v-5h-5M14.5 9.5l5-5M9.5 14.5l-5 5"/>"#
);
outline!(
    STOP,
    "stop",
    r#"<rect x="7" y="7" width="10" height="10" rx="2.2" fill="currentColor"/>"#
);
outline!(UP, "up", r#"<path d="M17 17 7.5 7.5M7.5 15V7.5H15"/>"#);
outline!(
    PENCIL,
    "pencil",
    r#"<path d="m14.5 6 3.5 3.5L9 18.5H5.5V15z"/><path d="m12.5 8 3.5 3.5"/>"#
);
outline!(
    REFRESH,
    "refresh",
    r#"<path d="M19 12a7 7 0 1 1-2.05-4.95"/><path d="M19 4.8v4.5h-4.5"/>"#
);
outline!(CHECK, "check", r#"<path d="m5.5 12.5 4.2 4.2 8.8-9.2"/>"#);
outline!(CLOSE, "close", r#"<path d="m7 7 10 10M17 7 7 17"/>"#);
outline!(
    TERMINAL,
    "terminal",
    r#"<path d="m5.5 7.5 4.5 4.5-4.5 4.5"/><path d="M12.5 16.5h6"/>"#
);
outline!(
    SPARK,
    "spark",
    r#"<path d="M12 4.5 13.6 9a2 2 0 0 0 1.4 1.4l4.5 1.6-4.5 1.6a2 2 0 0 0-1.4 1.4L12 19.5 10.4 15A2 2 0 0 0 9 13.6L4.5 12 9 10.4A2 2 0 0 0 10.4 9z"/>"#
);
outline!(
    AGENTS,
    "agents",
    r#"<circle cx="12" cy="5.8" r="2.3"/><circle cx="5.8" cy="17.6" r="2.3"/><circle cx="18.2" cy="17.6" r="2.3"/><path d="M10.8 7.8 7 15.6M13.2 7.8l3.8 7.8M8.1 17.6h7.8"/>"#
);
outline!(MENU, "menu", r#"<path d="M4.5 7h15M4.5 12h15M4.5 17h15"/>"#);
outline!(
    ARCHIVE,
    "archive",
    r#"<rect x="3.5" y="4.5" width="17" height="4" rx="1"/><path d="M5 8.5v9.5a1.5 1.5 0 0 0 1.5 1.5h11a1.5 1.5 0 0 0 1.5-1.5V8.5M10 12.5h4"/>"#
);
outline!(
    UNARCHIVE,
    "unarchive",
    r#"<rect x="3.5" y="4.5" width="17" height="4" rx="1"/><path d="M5 8.5v9.5a1.5 1.5 0 0 0 1.5 1.5h11a1.5 1.5 0 0 0 1.5-1.5V8.5M12 17v-5.5M9.5 14 12 11.5l2.5 2.5"/>"#
);
outline!(
    PIN,
    "pin",
    r#"<path d="M9 4.5h6M10 4.5v5.2L7 13.5h10l-3-3.8V4.5M12 13.5v6"/>"#
);
outline!(
    IMPORT,
    "import",
    r#"<path d="M12 4.5v9.5M8 10l4 4 4-4"/><path d="M5 16.5v1.5a1.5 1.5 0 0 0 1.5 1.5h11a1.5 1.5 0 0 0 1.5-1.5v-1.5"/>"#
);
outline!(
    SIDEBAR,
    "sidebar",
    r#"<rect x="3.5" y="5" width="17" height="14" rx="2.2"/><path d="M9.5 5v14"/>"#
);
outline!(
    FILE,
    "file",
    r#"<path d="M7 3.8h6.8l4.7 4.7v11a.8.8 0 0 1-.8.8H7a1 1 0 0 1-1-1V4.8a1 1 0 0 1 1-1z"/><path d="M13.5 3.8v4.9h5"/>"#
);
outline!(
    BRING_BACK,
    "bring-back",
    r#"<path d="M7 4.5v6a4 4 0 0 0 4 4h8"/><path d="m15.5 11 3.5 3.5-3.5 3.5"/>"#
);
outline!(
    WARNING,
    "warning",
    r#"<path d="M10.3 5.2a2 2 0 0 1 3.4 0l6.4 11.1a2 2 0 0 1-1.7 3H5.6a2 2 0 0 1-1.7-3z"/><path d="M12 10v3.6M12 16.6v.1"/>"#
);
outline!(
    TOOL,
    "tool",
    r#"<path d="M14.6 6.3a3.8 3.8 0 0 0 4.9 4.9l.2-.2-2.3-2.3.6-2.2 2.2-.6 2.3 2.3a3.8 3.8 0 0 1-5.6 4.4l-7.4 7.4a2 2 0 0 1-2.8-2.8l7.4-7.4a3.8 3.8 0 0 1 .5-3.5z"/>"#
);

/// The app logo (packaging/linux/burrow.svg) in its own colours.
pub static LOGO: Icon = Icon {
    name: "burrow-logo",
    view: 256.0,
    body: r##"<rect x="16" y="16" width="224" height="224" rx="52" fill="#17191e"/><g fill="none" stroke-linecap="round" stroke-width="15"><path d="M128 152 V84" stroke="#f38400"/><path d="M128 152 C128 114 80 120 74 84" stroke="#f3c300"/><path d="M128 152 C128 114 176 120 182 84" stroke="#3d9be0"/><path d="M128 200 V144" stroke="#d9d6d0"/></g><circle cx="74" cy="72" r="19" fill="#f3c300"/><circle cx="128" cy="68" r="19" fill="#f38400"/><circle cx="182" cy="72" r="19" fill="#3d9be0"/><circle cx="128" cy="200" r="15" fill="#d9d6d0"/>"##,
};

/// What a folder opens in (`editor::Editors::app`): code, or files.
pub fn app(id: &str) -> &'static Icon {
    if id == crate::editor::FILES {
        &FOLDER
    } else {
        &CODE
    }
}
