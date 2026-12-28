; BetterDrive for Windows: per-user installer (no administrator rights).
;
;   ISCC /DAppVersion=0.1.0 windows\installer.iss
;
; For Windows on ARM (binaries built for aarch64-pc-windows-msvc):
;   ISCC /DAppVersion=0.1.0 /DArm64 /DBinDir=..\target\aarch64-pc-windows-msvc\release windows\installer.iss
;
; Silent install, for Intune and other deployment tools:
;   BetterDrive-x.y.z-windows-x64-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
; Silent uninstall:
;   "%LOCALAPPDATA%\Programs\BetterDrive\unins000.exe" /VERYSILENT

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef BinDir
  #define BinDir "..\target\release"
#endif

[Setup]
AppId={{6F0B3C55-6A0E-4E0B-9B5B-6D2B7C1D8A41}
AppName=BetterDrive
AppVersion={#AppVersion}
AppPublisher=BetterDrive contributors
AppPublisherURL=https://github.com/keytrap-x86/BetterDrive
AppSupportURL=https://github.com/keytrap-x86/BetterDrive/issues
DefaultDirName={localappdata}\Programs\BetterDrive
DefaultGroupName=BetterDrive
DisableProgramGroupPage=yes
DisableDirPage=yes
PrivilegesRequired=lowest
#ifdef Arm64
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif
MinVersion=10.0.17763
WizardStyle=modern
SetupIconFile=..\crates\bd-app\windows\BetterDrive.ico
UninstallDisplayIcon={app}\BetterDrive.exe
UninstallDisplayName=BetterDrive
Compression=lzma2/max
SolidCompression=yes
OutputDir=..\target\installer
#ifdef Arm64
OutputBaseFilename=BetterDrive-{#AppVersion}-windows-arm64-setup
#else
OutputBaseFilename=BetterDrive-{#AppVersion}-windows-x64-setup
#endif
; The running app holds this mutex: setup closes it before replacing files.
AppMutex=BetterDrive.Running
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "fr"; MessagesFile: "compiler:Languages\French.isl"

[CustomMessages]
en.LaunchAtSignIn=Start BetterDrive when I sign in to Windows
fr.LaunchAtSignIn=Lancer BetterDrive à l'ouverture de session Windows
en.DesktopShortcut=Create a desktop shortcut
fr.DesktopShortcut=Créer un raccourci sur le bureau
en.RestoreFoldersFirst=Finish any folder import and restore your Windows folders in BetterDrive before uninstalling. Open Overview, then Import folders.
fr.RestoreFoldersFirst=Terminez tout import en cours et restaurez vos dossiers Windows dans BetterDrive avant la désinstallation. Ouvrez Vue d’ensemble, puis Importer des dossiers.

[Tasks]
Name: "autostart"; Description: "{cm:LaunchAtSignIn}"
Name: "desktopicon"; Description: "{cm:DesktopShortcut}"; Flags: unchecked

[Files]
Source: "{#BinDir}\betterdrive-app.exe"; DestDir: "{app}"; DestName: "BetterDrive.exe"; Flags: ignoreversion
Source: "{#BinDir}\betterdrive.exe"; DestDir: "{app}"; DestName: "betterdrive-cli.exe"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\BetterDrive"; Filename: "{app}\BetterDrive.exe"; AppUserModelID: "BetterDrive.App"
Name: "{userdesktop}\BetterDrive"; Filename: "{app}\BetterDrive.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "BetterDrive"; ValueData: """{app}\BetterDrive.exe"" --background"; Tasks: autostart; Flags: uninsdeletevalue
; Also clean up the Run value on uninstall if the user enabled launch-at-login from inside the app.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "BetterDrive"; Flags: uninsdeletevalue
; Explorer submenu and legacy top-level entries the app adds while its folder is shown: gone with the app.
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\BetterDrive"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.0.OpenOffice"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.1.Share"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.2.CopyLink"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.3.ManageAccess"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.4.ViewOnline"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.5.VersionHistory"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\BetterDrive.1.Share"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\BetterDrive.2.CopyLink"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\BetterDrive.3.ManageAccess"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\BetterDrive.4.ViewOnline"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.CopyLink"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\BetterDrive.ViewOnline"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\BetterDrive.CopyLink"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\BetterDrive.ViewOnline"; Flags: dontcreatekey uninsdeletekey

[Run]
; After a silent install too: the person finds BetterDrive running, ready to set up.
; An update the app installs by itself passes /relaunch=--background: no window.
Filename: "{app}\BetterDrive.exe"; Parameters: "{param:relaunch}"; Description: "{cm:LaunchProgram,BetterDrive}"; Flags: nowait postinstall

[UninstallRun]
; SharePoint's "Sync" links go back to the program that had them before.
Filename: "{app}\BetterDrive.exe"; Parameters: "--release-links"; Flags: runhidden; RunOnceId: "ReleaseLinks"
; Removes the folders' registrations with Windows (primary and any extra accounts).
; Files already downloaded stay as ordinary files; nothing changes on OneDrive.
Filename: "{app}\betterdrive-cli.exe"; Parameters: "unmount --all"; Flags: runhidden; RunOnceId: "Unmount"
; Reverts any active in-place OneDrive takeovers, restores migrated Known Folders,
; and restores OneDrive if BetterDrive stopped it.
Filename: "{app}\BetterDrive.exe"; Parameters: "--restore-on-uninstall"; Flags: runhidden; RunOnceId: "RestoreOnUninstall"

[Code]
var
  ProfileGuard: TFileStream;

function InitializeUninstall(): Boolean;
var
  DataDir: String;
begin
  DataDir := ExpandConstant('{localappdata}\BetterDrive\');
  Result := True;
  if DirExists(DataDir) then begin
    try
      { fmCreate opens this empty lock file exclusively. A running import
        already has it open. Do not remove the provider during a switch. }
      ProfileGuard := TFileStream.Create(DataDir + 'profile-install.lock', $FFFF);
      Result := not FileExists(DataDir + 'profile-folders.json');
    except
      Result := False;
    end;
    if not Result then
      SuppressibleMsgBox(CustomMessage('RestoreFoldersFirst'), mbError, MB_OK, IDOK);
  end;
end;

procedure DeinitializeUninstall();
begin
  if ProfileGuard <> nil then
    ProfileGuard.Free;
end;
