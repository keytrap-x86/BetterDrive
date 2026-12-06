//! The Cloud Files side: registration, placeholders, downloads.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cloud_filter::error::{CResult, CloudErrorKind};
use cloud_filter::filter::{info, ticket, Request, SyncFilter};
use cloud_filter::metadata::Metadata;
use cloud_filter::placeholder_create_info::PlaceholderCreateInfo;
use cloud_filter::root::{
    Connection, HydrationType, PopulationType, SecurityId, Session, SyncRootId, SyncRootIdBuilder,
    SyncRootInfo,
};
use cloud_filter::utility::{FileTime, WriteAt as _};

use crate::{chunks, Entry, Presentation, Source};

#[derive(Debug)]
pub enum Error {
    /// Windows refused a step; the text says which one.
    System(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::System(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for Error {}

fn system<E: std::fmt::Display>(step: &'static str) -> impl FnOnce(E) -> Error {
    move |e| Error::System(format!("{step}: {e}"))
}

/// A folder served by this process. Dropping it stops serving: the folder
/// and its placeholders stay, and files not yet downloaded cannot be opened
/// until the next [`mount`].
pub struct Mount {
    _connection: Connection<Filter>,
    path: PathBuf,
}

impl Mount {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn identity(presentation: &Presentation) -> Result<SyncRootId, Error> {
    Ok(SyncRootIdBuilder::new(&presentation.provider)
        .user_security_id(SecurityId::current_user().map_err(system("current user"))?)
        .account_name(&presentation.account)
        .build())
}

/// Registers `path` (an existing folder on an NTFS volume, empty the first
/// time) as an on-demand folder and starts answering Windows for it.
/// `root_id` is the identifier of the source's root folder.
pub fn mount(
    path: &Path,
    presentation: &Presentation,
    root_id: &str,
    source: Arc<dyn Source>,
) -> Result<Mount, Error> {
    let id = identity(presentation)?;
    if !id
        .is_registered()
        .map_err(system("reading the registration"))?
    {
        id.register(
            SyncRootInfo::default()
                .with_display_name(&presentation.display_name)
                .with_icon(&presentation.icon)
                .with_version(&presentation.version)
                // A file is downloaded whole the first time it is read.
                .with_hydration_type(HydrationType::Full)
                // A folder is listed the first time it is opened.
                .with_population_type(PopulationType::Full)
                .with_path(path)
                .map_err(system("folder path"))?,
        )
        .map_err(system("registering the folder"))?;
    }
    let filter = Filter {
        source,
        root_id: root_id.to_owned(),
        root: path.to_owned(),
    };
    let connection = Session::new()
        .connect(path, filter)
        .map_err(system("connecting to the folder"))?;
    Ok(Mount {
        _connection: connection,
        path: path.to_owned(),
    })
}

/// Removes the registration. Files already downloaded become ordinary
/// files; the others disappear from the folder. Nothing changes in the source.
pub fn unregister(presentation: &Presentation) -> Result<(), Error> {
    let id = identity(presentation)?;
    if id
        .is_registered()
        .map_err(system("reading the registration"))?
    {
        id.unregister()
            .map_err(system("removing the registration"))?;
    }
    Ok(())
}

struct Filter {
    source: Arc<dyn Source>,
    root_id: String,
    root: PathBuf,
}

impl Filter {
    /// The source's identifier for the item a request is about.
    fn id_of(&self, request: &Request) -> CResult<String> {
        let blob = request.file_blob();
        if blob.is_empty() {
            // Only the root has no identifier of its own.
            return if request.path() == self.root {
                Ok(self.root_id.clone())
            } else {
                Err(CloudErrorKind::InvalidRequest)
            };
        }
        String::from_utf8(blob.to_vec()).map_err(|_| CloudErrorKind::MetadataCorrupt)
    }
}

fn placeholder(entry: &Entry) -> PlaceholderCreateInfo {
    let mut metadata = if entry.is_folder {
        Metadata::directory()
    } else {
        Metadata::file().size(entry.size)
    };
    if let Some(time) = entry
        .modified
        .and_then(|secs| FileTime::from_unix_time_secs(secs).ok())
    {
        metadata = metadata.written(time).changed(time).created(time);
    }
    PlaceholderCreateInfo::new(&entry.name)
        .metadata(metadata)
        .blob(entry.id.clone().into_bytes())
        .mark_in_sync()
}

impl SyncFilter for Filter {
    fn fetch_placeholders(
        &self,
        request: Request,
        ticket: ticket::FetchPlaceholders,
        _info: info::FetchPlaceholders,
    ) -> CResult<()> {
        let id = self.id_of(&request)?;
        let entries = self
            .source
            .children(&id)
            .map_err(|_| CloudErrorKind::NetworkUnavailable)?;
        let mut placeholders: Vec<_> = entries.iter().map(placeholder).collect();
        ticket
            .pass_with_placeholders(&mut placeholders)
            .map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn fetch_data(
        &self,
        request: Request,
        ticket: ticket::FetchData,
        info: info::FetchData,
    ) -> CResult<()> {
        let id = self.id_of(&request)?;
        let range = info.required_file_range();
        let total = range.end - range.start;
        for (offset, len) in chunks(range.start, range.end) {
            let bytes = self
                .source
                .read(&id, offset, len)
                .map_err(|_| CloudErrorKind::NetworkUnavailable)?;
            if bytes.len() as u64 != len {
                // The file is not the size Windows was told: it changed in the source.
                return Err(CloudErrorKind::NotInSync);
            }
            ticket
                .write_at(&bytes, offset)
                .map_err(|_| CloudErrorKind::Unsuccessful)?;
            let _ = ticket.report_progress(total, offset + len - range.start);
        }
        Ok(())
    }

    // Read-only: `delete` and `rename` keep their default answer, a refusal.
}
