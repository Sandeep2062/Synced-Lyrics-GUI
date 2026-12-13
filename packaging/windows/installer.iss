; Synced Lyrics GUI - Inno Setup Script
; Generates a modern, clean Windows installer with upgrade data retention.

#define MyAppName "Synced Lyrics"
#ifndef MyAppVersion
  #define MyAppVersion "1.8.1"
#endif
#define MyAppPublisher "Synced Lyrics GUI contributors"
#define MyAppURL "https://github.com/Sandeep2062/Synced-Lyrics-GUI"
#define MyAppExeName "lyrics-desktop.exe"

[Setup]
AppId={{4E32B099-B08F-4DFA-A3BA-5C320A8610EF}}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
; Windows file properties shown by Explorer / SmartScreen. Keep these driven by
; MyAppVersion so the installer never advertises a stale version number.
VersionInfoVersion={#MyAppVersion}
VersionInfoProductVersion={#MyAppVersion}
VersionInfoProductName={#MyAppName}
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription={#MyAppName} Installer
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}
AppUpdatesURL={#MyAppURL}
DefaultDirName={autopf}\SyncedLyrics
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
OutputDir=..\..\dist
OutputBaseFilename=Synced-Lyrics-windows-x86_64-setup
SetupIconFile=..\..\assets\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
WizardResizable=no
CloseApplications=force
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DisableDirPage=auto
DisableProgramGroupPage=auto

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\synced-lyrics-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Registry]
; "Open with Synced Lyrics" (ProgID) and the Explorer right-click verb
; "Edit Tags with Synced Lyrics", which launches the app straight into the
; tag editor for that file (lyrics-desktop --edit-tags "%1"). Per-user keys
; (HKCU) match PrivilegesRequired=lowest; the shell verb hangs off
; SystemFileAssociations so only audio files get the entry.
Root: HKCU; Subkey: "Software\Classes\SyncedLyrics.Audio"; ValueType: string; ValueData: "Synced Lyrics Audio"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SyncedLyrics.Audio\DefaultIcon"; ValueType: string; ValueData: "{app}\{#MyAppExeName},0"
Root: HKCU; Subkey: "Software\Classes\SyncedLyrics.Audio\shell\open\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" ""%1"""
Root: HKCU; Subkey: "Software\Classes\.mp3\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.flac\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.m4a\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.mp4\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.m4b\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.ogg\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.oga\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.opus\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.wav\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.aac\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.aif\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\.aiff\OpenWithProgids"; ValueType: string; ValueName: "SyncedLyrics.Audio"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.mp3\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.mp3\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.flac\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.flac\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.m4a\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.m4a\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.mp4\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.mp4\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.m4b\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.m4b\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.ogg\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.ogg\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.oga\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.oga\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.opus\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.opus\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.wav\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.wav\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.aac\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.aac\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.aif\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.aif\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.aiff\shell\SyncedLyricsEditTags"; ValueType: string; ValueData: "Edit Tags with Synced Lyrics"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\SystemFileAssociations\.aiff\shell\SyncedLyricsEditTags\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" --edit-tags ""%1"""

[Code]
// Data Retention Guarantee:
// User configuration and libraries are stored in %APPDATA%\SyncedLyrics
// which is completely separate from the application installation directory {app}.
// Neither the installer upgrade step nor the uninstaller deletes user databases or settings.
