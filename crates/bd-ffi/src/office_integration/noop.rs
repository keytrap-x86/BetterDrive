//! Linux (and other non-Windows/macOS targets) no-op implementation.
//!
//! Microsoft Office does not ship a desktop application on Linux, so this module
//! intentionally exposes no fake support and compiles cleanly to no-ops.

use std::path::Path;

use crate::office_integration::core::{OfficeError, OfficeFileProps, RootConfig};
use crate::office_integration::OfficeIntegration;

pub struct NoopOfficeIntegration;

impl OfficeIntegration for NoopOfficeIntegration {
    fn register_root(&self, _root: &RootConfig) -> Result<(), OfficeError> {
        Ok(())
    }

    fn unregister_root(&self, _root_key: &str) -> Result<(), OfficeError> {
        Ok(())
    }

    fn on_file_synced(
        &self,
        _root_key: &str,
        _remote_id: &str,
        _local_path: &Path,
        _etag: Option<&str>,
    ) -> Result<(), OfficeError> {
        Ok(())
    }

    fn on_file_deleted(&self, _root_key: &str, _remote_id: &str) -> Result<(), OfficeError> {
        Ok(())
    }

    fn props_for_path(&self, _local_path: &Path) -> Result<Option<OfficeFileProps>, OfficeError> {
        Ok(None)
    }

    fn props_for_item(
        &self,
        _root_key: &str,
        _remote_id: &str,
        _local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError> {
        Ok(None)
    }
}
