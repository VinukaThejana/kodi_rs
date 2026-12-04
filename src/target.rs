//! What a card, row or search result leads to: something to play, or a folder to list.
//!
//! The web UI turns a target into a link (`views::AddonItem::href`); the MCP endpoint hands it
//! to the agent as an opaque id string (`movie:12`, `netflix:plugin://…`, `apple-tv:/us/show/…`)
//! and parses it back. Parsing applies the same rules as the web routes: an add-on path must be
//! inside that add-on, and a site's page must be a plain path on that site, so an id can't be
//! used to play or list arbitrary files on the Kodi box or open any other website.

use std::{fmt, str::FromStr};

use crate::{browser::Site, views::Service};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A library movie; plays (resuming).
    Movie(i64),
    /// A library episode; plays (resuming).
    Episode(i64),
    /// A library show; lists its episodes.
    Show(i64),
    /// An add-on item that plays, such as a Netflix title.
    AddonFile { service: Service, path: String },
    /// An add-on folder that lists, such as a Netflix show or season.
    AddonFolder { service: Service, path: String },
    /// A page of Apple TV or F1 TV (a title, a session); opens in the browser on the TV.
    Page { site: Site, path: String },
}

impl Target {
    pub fn plays(&self) -> bool {
        !matches!(self, Self::Show(_) | Self::AddonFolder { .. })
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Movie(id) => write!(f, "movie:{id}"),
            Self::Episode(id) => write!(f, "episode:{id}"),
            Self::Show(id) => write!(f, "show:{id}"),
            Self::AddonFile { service, path } => write!(f, "{}:{path}", service.slug()),
            Self::AddonFolder { service, path } => write!(f, "{}-folder:{path}", service.slug()),
            Self::Page { site, path } => write!(f, "{}:{path}", site.slug()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TargetError {
    #[error("unknown id {0:?}: use an id from search, a home row or a listing")]
    Unknown(String),
    #[error("{path:?} isn't a path in the {service} add-on")]
    Foreign { service: &'static str, path: String },
    #[error("{path:?} isn't a page of {site}")]
    OffSite { site: &'static str, path: String },
}

impl FromStr for Target {
    type Err = TargetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let unknown = || TargetError::Unknown(s.to_owned());
        let (scheme, rest) = s.split_once(':').ok_or_else(unknown)?;
        let library_id = || rest.parse::<i64>().map_err(|_| unknown());
        match scheme {
            "movie" => return Ok(Self::Movie(library_id()?)),
            "episode" => return Ok(Self::Episode(library_id()?)),
            "show" => return Ok(Self::Show(library_id()?)),
            _ => {}
        }
        if let Some(site) = Site::from_slug(scheme) {
            if site.page_url(rest).is_none() {
                return Err(TargetError::OffSite { site: site.name(), path: rest.to_owned() });
            }
            return Ok(Self::Page { site, path: rest.to_owned() });
        }
        let (slug, folder) = match scheme.strip_suffix("-folder") {
            Some(slug) => (slug, true),
            None => (scheme, false),
        };
        let service = Service::ALL.into_iter().find(|s| s.slug() == slug).ok_or_else(unknown)?;
        if !service.owns(rest) {
            return Err(TargetError::Foreign { service: service.name(), path: rest.to_owned() });
        }
        let path = rest.to_owned();
        Ok(if folder { Self::AddonFolder { service, path } } else { Self::AddonFile { service, path } })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        let targets = [
            Target::Movie(17),
            Target::Episode(3),
            Target::Show(7),
            Target::AddonFile {
                service: Service::Netflix,
                path: "plugin://plugin.video.netflix/play/movie/80211726/?profile_guid=X".into(),
            },
            Target::AddonFolder { service: Service::Netflix, path: "plugin://plugin.video.netflix/directory/show/1/".into() },
            Target::Page { site: Site::AppleTv, path: "/us/show/ted-lasso/umc.cmc.vtoh0mn0xn7t3c643xqonfzy".into() },
            Target::Page { site: Site::F1Tv, path: "/detail/1000010453/2026-qatar-grand-prix?action=play".into() },
        ];
        for target in targets {
            assert_eq!(target.to_string().parse::<Target>().unwrap(), target);
        }
    }

    #[test]
    fn refuses_paths_outside_the_add_on() {
        let err = "netflix:plugin://plugin.video.youtube/play/?video_id=x".parse::<Target>().unwrap_err();
        assert!(matches!(err, TargetError::Foreign { .. }));
        assert!("netflix-folder:/etc/".parse::<Target>().is_err());
        let err = "f1-tv://evil.example/".parse::<Target>().unwrap_err();
        assert!(matches!(err, TargetError::OffSite { .. }));
    }

    #[test]
    fn refuses_unknown_ids() {
        for id in ["", "movie", "movie:x", "file:/etc/passwd", "youtube:plugin://plugin.video.youtube/"] {
            assert!(id.parse::<Target>().is_err(), "{id}");
        }
    }
}
