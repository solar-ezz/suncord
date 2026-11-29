//! Sunbird launcher artwork replacing the alternate icons Discord ships.

struct Icon {
   stem:    &'static str,
   preview: &'static str,
   png:     &'static [u8],
   webp:    &'static [u8],
}

const PREVIEW_DIRS: &[&str] = &[
   "res/drawable-xhdpi-v4/images_native_custom_app_icons_",
   "res/drawable-xxhdpi-v4/images_native_custom_app_icons_",
];
const LAUNCHER_DIR: &str = "res/mipmap-xxxhdpi-v4/";

const ICONS: &[Icon] = &[
   Icon {
      stem:    "angry",
      preview: "angryicon_angryicon",
      png:     include_bytes!("../brand/icons/gear-gta-vi.png"),
      webp:    include_bytes!("../brand/icons/gear-gta-vi.webp"),
   },
   Icon {
      stem:    "beanie",
      preview: "beanieicon_beanieicon",
      png:     include_bytes!("../brand/icons/gear-inverse.png"),
      webp:    include_bytes!("../brand/icons/gear-inverse.webp"),
   },
   Icon {
      stem:    "blush",
      preview: "blushicon_blushicon",
      png:     include_bytes!("../brand/icons/gear-mono-dark.png"),
      webp:    include_bytes!("../brand/icons/gear-mono-dark.webp"),
   },
   Icon {
      stem:    "camo",
      preview: "camoicon_camoicon",
      png:     include_bytes!("../brand/icons/gear-mono-light.png"),
      webp:    include_bytes!("../brand/icons/gear-mono-light.webp"),
   },
   Icon {
      stem:    "cherry_blossom",
      preview: "cherryblossomicon_cherryblossomicon",
      png:     include_bytes!("../brand/icons/gear-classic.png"),
      webp:    include_bytes!("../brand/icons/gear-classic.webp"),
   },
   Icon {
      stem:    "circuit",
      preview: "circuiticon_circuiticon",
      png:     include_bytes!("../brand/icons/gear-deep.png"),
      webp:    include_bytes!("../brand/icons/gear-deep.webp"),
   },
   Icon {
      stem:    "controller",
      preview: "controllericon_controllericon",
      png:     include_bytes!("../brand/icons/sun-gta-vi.png"),
      webp:    include_bytes!("../brand/icons/sun-gta-vi.webp"),
   },
   Icon {
      stem:    "gaming",
      preview: "gamingicon_gamingicon",
      png:     include_bytes!("../brand/icons/sun-classic.png"),
      webp:    include_bytes!("../brand/icons/sun-classic.webp"),
   },
   Icon {
      stem:    "manga",
      preview: "mangaicon_mangaicon",
      png:     include_bytes!("../brand/icons/sun-inverse.png"),
      webp:    include_bytes!("../brand/icons/sun-inverse.webp"),
   },
   Icon {
      stem:    "mushroom",
      preview: "mushroomicon_mushroomicon",
      png:     include_bytes!("../brand/icons/sun-deep.png"),
      webp:    include_bytes!("../brand/icons/sun-deep.webp"),
   },
   Icon {
      stem:    "pirate",
      preview: "pirateicon_pirateicon",
      png:     include_bytes!("../brand/icons/sun-mono-dark.png"),
      webp:    include_bytes!("../brand/icons/sun-mono-dark.webp"),
   },
   Icon {
      stem:    "y2k",
      preview: "y2kicon_y2kicon",
      png:     include_bytes!("../brand/icons/sun-mono-light.png"),
      webp:    include_bytes!("../brand/icons/sun-mono-light.webp"),
   },
];

/// The replacement for a resource Discord ships, if Sunbird provides one.
pub fn replacement(name: &str) -> Option<&'static [u8]> {
   for icon in ICONS {
      if PREVIEW_DIRS.iter().any(|dir| {
         name
            .strip_prefix(dir)
            .and_then(|file| file.strip_suffix(".png"))
            == Some(icon.preview)
      }) {
         return Some(icon.png);
      }
      if let Some(file) = name.strip_prefix(LAUNCHER_DIR)
         && let Some(rest) = file.strip_prefix(icon.stem)
         && matches!(rest, ".webp" | "_foreground.webp" | "_round.webp")
      {
         return Some(icon.webp);
      }
   }
   None
}
