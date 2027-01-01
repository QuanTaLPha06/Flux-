; Inno Setup 6 installer script for Flux v1.0.0
; Compile with: D:\InnoSetup\ISCC.exe installer\flux_setup.iss

#define MyAppName "Flux"
#define MyAppVersion "1.0.0"
#define MyAppPublisher "Flux Suite"
#define MyAppExeName "Flux.exe"
#define MyAppURL "https://flux-suite.local"

[Setup]
AppId={{8F6D72B4-5A19-4C7A-9F3B-4E12B89A1C10}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}
AppUpdatesURL={#MyAppURL}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
OutputDir=..\dist
OutputBaseFilename=FluxSetup-{#MyAppVersion}
SetupIconFile=..\assets\flux.ico
UninstallDisplayIcon={app}\flux.ico
UninstallDisplayName={#MyAppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=force
RestartApplications=no
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Additional icons:"
Name: "autostart"; Description: "Start Flux automatically when Windows starts"; GroupDescription: "Startup:"; Flags: unchecked

[Files]
; Rename daemon binary to Flux.exe so Task Manager shows Flux everywhere
Source: "..\target\release\flux-daemon.exe"; DestDir: "{app}"; DestName: "Flux.exe"; Flags: ignoreversion
Source: "..\target\release\flux-overlay.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\flux.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\flux.ico"
Name: "{group}\{#MyAppName} Studio"; Filename: "{app}\flux-overlay.exe"; IconFilename: "{app}\flux.ico"
Name: "{group}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\flux.ico"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Flux"; ValueData: """{app}\{#MyAppExeName}"" --headless"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Launch {#MyAppName}"; Flags: nowait postinstall skipifsilent
