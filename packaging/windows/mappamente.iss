; Inno Setup installer for Mappamente (per-user install, no admin rights).
; Build with:
;   ISCC.exe /DAppVersion=0.4.0 /DRepoRoot=<repo> /DBinDir=<release-dir> packaging\windows\mappamente.iss

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef RepoRoot
  #define RepoRoot "..\.."
#endif
#ifndef BinDir
  #define BinDir RepoRoot + "\target\release"
#endif

#define AppName "Mappamente"
#define AppPublisher "Mappamente contributors"
#define AppURL "https://github.com/Marcu08/mappamente"

[Setup]
AppId={{7D2E6B0A-9C42-4E6B-A1D3-5A0E6C2F8B21}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#RepoRoot}
OutputBaseFilename=Mappamente-{#AppVersion}-windows-x64-setup
SetupIconFile={#RepoRoot}\assets\mappamente.ico
UninstallDisplayIcon={app}\mappamente.ico
UninstallDisplayName={#AppName}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesAssociations=yes
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "italian"; MessagesFile: "compiler:Languages\Italian.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "associate"; Description: "Associate .mappa files with Mappamente"; GroupDescription: "File associations:"

[Files]
Source: "{#BinDir}\mappamente-desktop.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\mappamente.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\mappamente-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\assets\mappamente.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\docs\BUILDING.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "{#RepoRoot}\docs\cli.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "{#RepoRoot}\docs\design.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "{#RepoRoot}\docs\file-format.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "{#RepoRoot}\docs\logo.svg"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "{#RepoRoot}\docs\preview.png"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "{#RepoRoot}\docs\preview-dark.png"; DestDir: "{app}\docs"; Flags: ignoreversion

[Icons]
Name: "{group}\Mappamente"; Filename: "{app}\mappamente-desktop.exe"; IconFilename: "{app}\mappamente.ico"
Name: "{group}\Uninstall Mappamente"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Mappamente"; Filename: "{app}\mappamente-desktop.exe"; IconFilename: "{app}\mappamente.ico"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Classes\.mappa"; ValueType: string; ValueName: ""; ValueData: "Mappamente.Map"; Flags: uninsdeletevalue; Tasks: associate
Root: HKCU; Subkey: "Software\Classes\Mappamente.Map"; ValueType: string; ValueName: ""; ValueData: "Mappamente Map"; Flags: uninsdeletekey; Tasks: associate
Root: HKCU; Subkey: "Software\Classes\Mappamente.Map\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\mappamente.ico"; Tasks: associate
Root: HKCU; Subkey: "Software\Classes\Mappamente.Map\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\mappamente-desktop.exe"" ""%1"""; Tasks: associate

[Run]
Filename: "{app}\mappamente-desktop.exe"; Description: "{cm:LaunchProgram,Mappamente}"; Flags: nowait postinstall skipifsilent
