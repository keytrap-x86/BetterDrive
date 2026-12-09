//! Types shared by every core crate. No OS or network dependency.

pub mod names;
pub mod ooxml;
pub mod private_fs;

use serde::{Deserialize, Serialize};

/// Kind of Microsoft account: the two do not behave the same in Graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountKind {
    /// Compte Microsoft personnel (MSA).
    Personal,
    /// Work or school account (Entra ID), OneDrive for Business and SharePoint.
    Business,
}

impl AccountKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountKind::Personal => "personal",
            AccountKind::Business => "business",
        }
    }
}

/// Effective user permissions on a OneDrive / SharePoint item or folder.
///
/// Stored as a compact bitmask (`u8`) in SQLite (`items.perms`) so permission
/// tracking adds zero per-item heap overhead even on million-file drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemPermissions(u8);

impl ItemPermissions {
    /// SharePoint `AddListItems` (bit 1 in `SP.BasePermissions.Low`): create files/folders inside this folder.
    pub const ADD: u8 = 1 << 0;
    /// SharePoint `EditListItems` (bit 2): modify file content, rename, or move.
    pub const EDIT: u8 = 1 << 1;
    /// SharePoint `DeleteListItems` (bit 3): delete this item or folder.
    pub const DELETE: u8 = 1 << 2;
    /// Checked out by another user on SharePoint (file cannot be edited or deleted).
    pub const CHECKED_OUT_OTHER: u8 = 1 << 3;
    /// Library requires documents to be checked out before editing (`ForceCheckout`).
    pub const REQUIRE_CHECKOUT: u8 = 1 << 4;

    const VALID_MASK: u8 = Self::ADD | Self::EDIT | Self::DELETE | Self::CHECKED_OUT_OTHER | Self::REQUIRE_CHECKOUT;

    /// Full read/write/add/delete permissions (default for a user's own OneDrive).
    pub const FULL: Self = Self(Self::ADD | Self::EDIT | Self::DELETE);
    /// Strictly view-only (e.g. SharePoint Visitor / Read permission level).
    pub const READ_ONLY: Self = Self(0);

    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::VALID_MASK)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Decodes SharePoint's `EffectiveBasePermissions.Low` 32-bit mask together
    /// with library `ForceCheckout` and checkout-by-another-user state.
    pub const fn from_sp_low_mask(low: u32, force_checkout: bool, checked_out_by_other: bool) -> Self {
        const SP_ADD_LIST_ITEMS: u32 = 1 << 1; // 0x0000_0002
        const SP_EDIT_LIST_ITEMS: u32 = 1 << 2; // 0x0000_0004
        const SP_DELETE_LIST_ITEMS: u32 = 1 << 3; // 0x0000_0008

        let mut bits = 0u8;
        if low & SP_ADD_LIST_ITEMS != 0 {
            bits |= Self::ADD;
        }
        if low & SP_EDIT_LIST_ITEMS != 0 {
            bits |= Self::EDIT;
        }
        if low & SP_DELETE_LIST_ITEMS != 0 {
            bits |= Self::DELETE;
        }
        if checked_out_by_other {
            bits |= Self::CHECKED_OUT_OTHER;
        }
        if force_checkout {
            bits |= Self::REQUIRE_CHECKOUT;
        }
        Self(bits)
    }

    /// True if the user can create new files or folders inside this folder.
    pub const fn can_add(self) -> bool {
        (self.0 & Self::ADD != 0) && (self.0 & Self::REQUIRE_CHECKOUT == 0)
    }

    /// True if the user can edit file contents, rename, or move this item.
    pub const fn can_edit(self) -> bool {
        (self.0 & Self::EDIT != 0) && (self.0 & (Self::CHECKED_OUT_OTHER | Self::REQUIRE_CHECKOUT) == 0)
    }

    /// True if the user can delete this item or folder.
    pub const fn can_delete(self) -> bool {
        (self.0 & Self::DELETE != 0) && (self.0 & (Self::CHECKED_OUT_OTHER | Self::REQUIRE_CHECKOUT) == 0)
    }

    /// True if blocked by a SharePoint checkout lock or library `ForceCheckout` policy.
    pub const fn is_locked(self) -> bool {
        self.0 & (Self::CHECKED_OUT_OTHER | Self::REQUIRE_CHECKOUT) != 0
    }

    pub const fn is_checked_out_other(self) -> bool {
        self.0 & Self::CHECKED_OUT_OTHER != 0
    }

    pub const fn requires_checkout(self) -> bool {
        self.0 & Self::REQUIRE_CHECKOUT != 0
    }

    /// Coarse read-only summary used by OS badges, `FILE_ATTRIBUTE_READONLY`,
    /// NTFS folder ACLs, and Office `ofv` vs `ofe` launch selection.
    pub const fn is_read_only(self, is_folder: bool) -> bool {
        if is_folder {
            !self.can_add()
        } else {
            !self.can_edit()
        }
    }

    pub const fn with(self, flag: u8) -> Self {
        Self((self.0 | flag) & Self::VALID_MASK)
    }

    pub const fn without(self, flag: u8) -> Self {
        Self(self.0 & !flag)
    }
}

impl Default for ItemPermissions {
    fn default() -> Self {
        Self::FULL
    }
}

/// State of an item as a delta page shows it in Graph.
///
/// Items are tracked by `id`, never by path: delta gives no reliable path
/// and does not return the descendants of a renamed folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItem {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    pub etag: Option<String>,
    pub ctag: Option<String>,
    pub quick_xor_hash: Option<String>,
    /// Modification date, ISO 8601 as Graph returns it.
    pub modified: Option<String>,
    /// Package (OneNote notebook): a folder on the server that clients do not
    /// sync as a folder. Its content must not be touched.
    pub package: bool,
    /// True when Graph reports a `shared` facet on this item (shared with others).
    pub shared: bool,
    /// When `publication.level == "checkout"`, the email/UPN or user ID of who
    /// currently has the file checked out on SharePoint (`None` when published/unchecked-out).
    pub checked_out_by: Option<String>,
    /// Target drive ID when this item is a cross-drive shortcut (`remoteItem`) or mounted shared item.
    pub remote_drive_id: Option<String>,
    /// Target item ID in `remote_drive_id` when this item is a cross-drive shortcut or mounted shared item.
    pub remote_item_id: Option<String>,
}

impl RemoteItem {
    /// True when this item points to a target item in another drive (`remoteItem` facet or mounted child).
    pub fn is_remote_shortcut(&self) -> bool {
        self.remote_drive_id.as_deref().is_some_and(|s| !s.is_empty())
            && self.remote_item_id.as_deref().is_some_and(|s| !s.is_empty())
    }
}

/// One change in the delta feed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum RemoteChange {
    Upsert(RemoteItem),
    /// Graph only sends the id (and not always the name) for a deletion.
    Deleted {
        id: String,
    },
}

/// One page of the delta feed. It is processed, written, then released.
#[derive(Debug, Default)]
pub struct DeltaPage {
    pub changes: Vec<RemoteChange>,
    /// Link to the next page of the same enumeration.
    pub next_link: Option<String>,
    /// Present on the last page: token to replay for future changes.
    pub delta_link: Option<String>,
}

/// Extracts the 32-character lowercase hex SharePoint `UniqueId` GUID from a
/// Graph `eTag` such as `"\"{C24F0B0E-5DCB-4EB6-8946-8F30F7604D5D},5\""`.
pub fn extract_etag_guid(etag: &str) -> Option<String> {
    let start = etag.find('{')?;
    let end_rel = etag[start + 1..].find('}')?;
    let inside = &etag[start + 1..start + 1 + end_rel];
    let compact: String = inside.chars().filter(|&c| c != '-').collect();
    if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(compact.to_ascii_lowercase())
    } else {
        None
    }
}

/// Normalizes a GUID string (with or without braces/hyphens) to 32 lowercase hex chars.
pub fn normalize_guid(raw: &str) -> Option<String> {
    let compact: String = raw
        .trim()
        .trim_matches(|c| c == '{' || c == '}' || c == '"')
        .chars()
        .filter(|&c| c != '-')
        .collect();
    if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(compact.to_ascii_lowercase())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_permissions_decode_sharepoint_low_mask() {
        // Visitor / Read: ViewListItems (1) only
        let read = ItemPermissions::from_sp_low_mask(0x0000_0001, false, false);
        assert!(!read.can_add());
        assert!(!read.can_edit());
        assert!(!read.can_delete());
        assert!(read.is_read_only(false));
        assert!(read.is_read_only(true));
        assert!(!read.is_locked());

        // Contribute without Delete: View + Add + Edit (0x7)
        let no_del = ItemPermissions::from_sp_low_mask(0x0000_0007, false, false);
        assert!(no_del.can_add());
        assert!(no_del.can_edit());
        assert!(!no_del.can_delete());
        assert!(!no_del.is_read_only(false));
        assert!(!no_del.is_read_only(true));

        // Full Contribute: View + Add + Edit + Delete (0xF)
        let full = ItemPermissions::from_sp_low_mask(0x0000_000F, false, false);
        assert_eq!(full, ItemPermissions::FULL);
        assert!(full.can_add() && full.can_edit() && full.can_delete());

        // Checked out by someone else: edit & delete blocked, locked = true
        let checked_out = ItemPermissions::from_sp_low_mask(0x0000_000F, false, true);
        assert!(checked_out.is_locked());
        assert!(checked_out.is_checked_out_other());
        assert!(!checked_out.can_edit());
        assert!(!checked_out.can_delete());
        assert!(checked_out.is_read_only(false));

        // ForceCheckout library: read-only & locked even with full base permissions
        let force_co = ItemPermissions::from_sp_low_mask(0x0000_000F, true, false);
        assert!(force_co.is_locked());
        assert!(force_co.requires_checkout());
        assert!(!force_co.can_add());
        assert!(!force_co.can_edit());
        assert!(!force_co.can_delete());
        assert!(force_co.is_read_only(false));
        assert!(force_co.is_read_only(true));
    }

    #[test]
    fn etag_guid_extraction_normalizes_case_and_braces() {
        assert_eq!(
            extract_etag_guid("\"{C24F0B0E-5DCB-4EB6-8946-8F30F7604D5D},5\"").as_deref(),
            Some("c24f0b0e5dcb4eb689468f30f7604d5d")
        );
        assert_eq!(
            normalize_guid("c24f0b0e-5dcb-4eb6-8946-8f30f7604d5d").as_deref(),
            Some("c24f0b0e5dcb4eb689468f30f7604d5d")
        );
        assert_eq!(extract_etag_guid("plain-etag"), None);
    }
}
