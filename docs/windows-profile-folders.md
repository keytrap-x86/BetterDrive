# Windows profile folders

At the end of setup, choose folders to import or select **Maybe later** to leave Windows locations alone. You can reopen **Overview → Import folders** on the account you want to use. The six checkboxes start empty. If the BetterDrive folder is disabled, enable it in File Explorer from this screen first.

## Before you confirm

1. Choose any combination of Desktop, Documents, Pictures, Music, Videos and Downloads. Check the email address, especially if you use both personal and work accounts. For a SharePoint library, **Overview → Check folder sizes** compares eligible local folders with the site's reported space. This comparison is read-only. Windows folder moves require a personal or work OneDrive.
2. Compare **Total selected**, **To upload** and **Free in the cloud**. System and temporary files kept only on this PC count toward the total size. BetterDrive reads directory listings without opening each file and warns as soon as the upload exceeds the reported space. Large folders can still take time to count. Deselect folders or free up space if needed. Use **Check again** to refresh the sizes and quota after making changes.
3. Close programs writing to these folders. Choose **Review selection** for the detailed file checks, destination and local disk space. BetterDrive checks the live quota again at review and confirmation. Microsoft may omit capacity information. If the screen shows **Unknown**, you can continue at the risk of running out of space. A quota check cannot reserve storage.
4. Review any alternative name. If a folder or file already uses the name locally or on OneDrive, including a folder hidden by selective sync, BetterDrive proposes a separate location such as `Desktop (BetterDrive)`. It will not merge your personal files into an existing folder.
5. Check the proposed mode. BetterDrive compares the space available on the destination volume with the size of the whole selection plus an estimate for metadata. If a local copy would exceed that budget it automatically selects **Progressive move**. If the mode changes between review and confirmation, the app shows the new plan for approval. A location or inventory change may require another review.

Windows reads the new location through its [Known Folder API](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shsetknownfolderpath). Programs that use a fixed path or have a file open may still use the old location. Reopen them and check their save settings. BetterDrive leaves files created or changed at the old location there.

Keep an independent backup of important data. Changes and deletions in BetterDrive sync across devices. Open **Overview → Import folders** to check progress. You can close the window and leave BetterDrive running in the tray.

## Desktop location and icon positions

After an in-place OneDrive takeover, check the Desktop path in **Overview → Import folders**. If Windows already points inside the folder BetterDrive took over, the path can still contain `OneDrive` and a localized name such as `Bureau`. No second move is needed.

For a manual layout, leave Explorer running with **Auto arrange icons** off. BetterDrive records icon positions before the move and reapplies them as matching icons appear in the new location. Allow a few seconds for Explorer to refresh. A progressive move keeps the positions in the local progress database so it can resume after a restart. Missing or ambiguous icons may need manual placement. BetterDrive leaves automatic arrangement settings alone and cannot reconstruct positions lost before this feature was available.

## Progressive move on a low-space disk

Windows keeps its original location during the transfer. Files gradually move out of that folder and into BetterDrive. **Original folder** and **BetterDrive folder** let you reach both locations. Close applications that save to the original path and avoid editing the selected folders until the move finishes.

1. BetterDrive records the identity, size, timestamps and fingerprints of each eligible original. It reserves a new folder on the signed-in drive and saves the inventory and progress records outside the synced tree.
2. It uploads directly from the original, using an [upload session](https://learn.microsoft.com/en-us/graph/api/driveitem-createuploadsession?view=graph-rest-1.0) for large files. It refuses to overwrite a name already in use.
3. It reads the [remote contents](https://learn.microsoft.com/en-us/graph/api/driveitem-get-content?view=graph-rest-1.0) back in ranges of up to 4 MiB, checks the version and compares the SHA-256 digest. It also checks the item ID, name, parent chain, size and agreement with the sync provider.
4. It makes the file available on demand as a [Windows Cloud Files placeholder](https://learn.microsoft.com/en-us/windows/win32/api/cfapi/nf-cfapi-cfcreateplaceholders). The destination must carry the correct identity and version, be in sync and contain no unsent changes. BetterDrive rechecks the signed-in drive, Windows location and locked original. Only a matching original can be removed, using the same handle that was checked.
5. The app records completion per file. Before redirecting Windows, it checks the complete OneDrive listing and the local placeholders against the recorded IDs. A changed server version requires a fresh content check. A missing file blocks the switch. BetterDrive then changes the Windows location, reads it back and removes only empty original directories with matching identities. New, changed or local-only items can remain at the old location. Use **Show remaining files** to inspect them.

The largest file can exceed the remaining free space. You still need room for the inventory, progress records, provider database and placeholders, plus the normal OneDrive quota. If the disk is full, free some space and retry. Opening an online-only file later requires connectivity and enough space to download it. Verification uses roughly one download in addition to the upload. Retries may use more data.

If verification stalls, leave both locations intact. Network loss, a paused sync or a locked original can delay the move. BetterDrive retries after a restart. A saved item ID lets the app repeat verification without uploading the file again. If a write response was lost, it checks the destination before retrying. Completed files are never removed a second time, even if a new file now occupies the old path. A changed file that has yet to upload needs attention. Inspect both versions before stopping and reviewing the folder again.

## When there is room for a complete local copy

Windows starts using the verified BetterDrive copy first. BetterDrive uploads the files in the background and waits for the entire folder to sync before removing any originals.

- **Syncing and verifying** means the original files are still needed. BetterDrive waits for every imported file and directory, including empty ones, to have a synchronized Windows Cloud Files identity. It checks the signed-in drive and reserved folder directly on OneDrive, lists all pages of each relevant directory and matches parent, item ID, name, kind and file size. For each file it checks the provider version and [OneDrive checksum](https://learn.microsoft.com/en-us/graph/api/resources/hashes?view=graph-rest-1.0). If the checksum is unavailable, it reads the matching server version and compares SHA-256 digests. It also rereads the imported files in BetterDrive against the saved digests. A change to the reported OneDrive folder revision during verification cancels that attempt.
- While removal is in progress, BetterDrive rechecks the [Windows identity](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_id_info), creation and modification times, contents of both files, synchronization status and Windows location. It removes only the verified original, through its open handle. It removes a directory only when it is empty and still has its original identity.
- **Synced and moved** means Windows uses the folder in BetterDrive and its old directory is gone. **Show remaining files** opens the old location if anything remains. Files added, changed or replaced there, ignored system or temporary files, compatibility junctions and files with custom data streams can remain. A download with different local zone metadata also stays in place. Check these items individually.
- If the connection drops before confirmation, the app pauses or a file is locked, BetterDrive retries automatically while running. After an interruption it loads the saved inventory and repeats verification before continuing. A missing or mismatched file on OneDrive, or a change to the BetterDrive copy, can keep verification pending. Check Activity, the paths and the OneDrive account. Preserve both versions if they differ.
- For imports from a version that promised a permanent local backup, **Finish moving** requires separate confirmation. BetterDrive compares both trees before enrolling them for the same checks. It leaves them alone if they differ.

## What the importer checks

- The path comes from Windows. The app checks redirection policy, signed-in drive, Windows sync registration and root write access. For folders already controlled by OneDrive, use the existing OneDrive migration flow. Disconnect other providers before moving their folders.
- Source and destination must be separate, on fixed local disks, outside conflicting profile folders, account data and other detected sync roots. Use volumes supporting Windows permissions and file streams. The shell paths must fit the Windows Known Folder limit.
- The scan refuses unsupported links, encrypted or unavailable files, unreadable items, conflicting names, sync exclusions, oversize files and incompatible OneDrive paths. It leaves the old hidden Windows compatibility junctions under Documents in the original folder. System and temporary files ignored by sync stay at the original location. The full-copy mode also copies them locally.
- In full-copy mode the app stages a temporary copy on the destination volume, outside the watched tree with restricted permissions. The importer compares file contents byte by byte, rechecks the tree and watches for late writes. Windows file copy preserves supported file streams locally. OneDrive uploads the main contents. Custom sharing permissions, alternate streams and hard-link relationships are not cloud backups.
- Both modes ask OneDrive to create the new folder with conflict handling set to fail. An offline queued operation cannot satisfy this check. The app saves the account, drive ID, remote folder ID and both paths before publishing anything locally. Each mode changes the Windows location at the point described above.
- Each folder completes independently. Cancelling leaves completed folders active. A failed operation can leave an empty reserved folder on OneDrive, or a full copy already syncing if Windows refused the switch. No automatic cleanup deletes that copy.

## Recovery

Reopen **Overview → Import folders** for the same account. If Microsoft requires a new sign-in, choose **Overview → Manage folders**. In full-copy mode you can switch back to an intact original before removal begins. A progressive transfer can leave a partial original from the first file onward. After the Windows location changes, reconnect the account and use **Restore** to rebuild a complete local folder. Allow space for the downloads and local copy.

| Situation | What to do |
| --- | --- |
| A progressive move is still running | Open both folders from the status row. Use Pause to interrupt transfers temporarily. Resume synchronization to continue. |
| You want to stop a progressive move before Windows switches | Choose **Stop moving** and confirm. Files already moved stay in BetterDrive. Remaining originals stay where they are. Check both locations before signing out. A new import uses a separate destination if the previous one is occupied. |
| The app was interrupted during copying | Use **Show copy in File Explorer** to inspect any reported incomplete working folder. The original source remains in place. Remove the incomplete copy only after checking it. Run the import again. |
| A copy was published and Windows still uses the original | Choose **Review → Resume import**. BetterDrive checks the remote identity and compares both trees before changing the location. A difference stops the switch. |
| Someone changed the location outside BetterDrive | Check the current Windows location. **Clear record** removes the stale association after confirmation and leaves all files where they are. |
| Windows uses BetterDrive and you want to go back | Choose **Restore**. The app downloads cloud-only files for this folder, verifies a new local copy and moves any folder at the original location aside as `… (BetterDrive backup)`, using a unique suffix if necessary. The BetterDrive copy stays in place. |
| The drive is unavailable or full | In full-copy mode before removal starts, **Use the original copy** is a separate confirmation. It points Windows to the local directory as it exists now, without copying files. Check that directory first. Newer files may exist only in BetterDrive. |
| The sign-in expired or the drive database was rebuilt | Reconnect the original OneDrive account. BetterDrive checks its drive ID before publishing credentials to the sync worker. If removal has begun, the old folder may be incomplete. Restore from the correct drive after reconnecting. |
| A file is locked, unreadable or changing | Close the application writing to it, check permissions or connectivity and retry. A failed restoration keeps the previous association available for recovery. |

Restore active folders or review interrupted associations before unlinking, removing the account, turning off its folder or uninstalling BetterDrive. The per-user uninstaller also checks in silent mode. Keep the shared recovery file `%LOCALAPPDATA%\BetterDrive\profile-folders.json`, the inventories `.profile-move-*.jsonl` and the progressive checkpoints `.profile-move-*.sqlite` in each account's data directory intact. Missing or invalid progress data blocks further automatic removal. If damaged, preserve the available copies and recovery files before troubleshooting.

### Enterprise removal

The per-machine MSI checks the journal for the user running the uninstall. A deployment running as SYSTEM or another administrator cannot rely on that check for other profiles. Before removing the MSI, finish all imports and run this check in **each affected user's session**. Postpone removal for any profile that still needs recovery. Ordinary MSI upgrades keep the association.

```powershell
$journal = Join-Path $env:LOCALAPPDATA 'BetterDrive\profile-folders.json'
if (Test-Path -LiteralPath $journal -ErrorAction Stop) {
    throw 'Restore Windows folders for this user in BetterDrive before uninstalling.'
}
```

## Windows release checks

Use a disposable Windows 10 or 11 profile, a test drive and non-sensitive fixtures. Do not exercise shell redirection against a working profile.

- Complete setup with **Maybe later**, restart and reopen the Overview button. Verify that every checkbox is empty. Repeat with one folder selected and check that other folders are unchanged.
- Select a large Documents tree and toggle other folders. Check the running total and the warning when the combined upload exceeds the test quota. Confirm **Review selection** stays disabled while counting and during a shortfall. Free space, choose **Check again** and compare the final totals with review. Verify SharePoint offers only a comparison.
- Arrange several shortcuts, folders, a Public Desktop shortcut and Recycle Bin across two monitors. Check positions after full-copy import, progressive import with a restart, restore and in-place takeover of a localized Desktop. Confirm the adopted Desktop no longer appears as pending. Repeat with automatic arrangement enabled and verify that the setting is unchanged.
- On a separate small test volume, select a set of files larger than its available space. Include one file larger than the available space. Keep working space for metadata and never fill the system drive. Check the progressive review, the two locations, free space and online-only status. Confirm newly created files at the old location survive.
- In progressive mode, interrupt a large upload, a verification read, the interval after the first original disappears, and the final shell switch in separate runs. Restart, check progress, verify the content of each file from another client, then restore on a volume with sufficient space. Repeat with a lost response, a changed remote version, a paused sync and an explicit stop. Check that the switch happens only at the end.
- In full-copy mode, verify the original and new paths in Explorer and from an application using the Windows Known Folder API. Throttle the upload, create a file through the shell, interrupt connectivity and restart. Confirm all originals remain until the final upload is verified. Reconnect and verify that the matching originals disappear automatically.
- Include Unicode names, empty subdirectories, read-only files, a download with a Zone.Identifier stream, a custom data stream, an exclusively locked file, a junction cycle and a policy-denied folder. Check a custom destination on a second fixed disk.
- Test conflicting local and remote items, a hidden folder, a shared folder and a concurrent change on another device during verification. Verify that unrelated contents remain untouched. Pause sync, exhaust the quota and interrupt connectivity before confirming.
- Cancel a multi-folder move. Terminate the app during staging, after publication and after the Windows switch in separate runs. Also interrupt removal after at least one original disappears. Restart, inspect the reported state and verify that restoring stays available and switching to a partial original is disabled. Test both resuming and clearing a detached record.
- Rename or delete a protected root from another device. Check the local path before restoring. Try selective sync, unlinking, CLI unmount and silent uninstall while the association exists.
- While uploads are blocked, add a file at the old location, change another original and replace one with a new file of the same size. Confirm those files remain after other originals are removed. Restore with a cloud-only file and check the uniquely named backup. Repeat after all originals have gone. Test the offline original-copy option separately before removal starts.
- For the MSI, check a same-user removal with an active import, an upgrade, and a managed removal after restoring all affected user profiles.
