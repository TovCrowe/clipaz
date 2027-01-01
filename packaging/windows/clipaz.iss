#ifndef AppVersion
  #error "AppVersion must be defined via /DAppVersion=<version>"
#endif
#ifndef StageDir
  #error "StageDir must be defined via /DStageDir=<path>"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

[Setup]
; Stable GUID: never change across releases so upgrades replace in place cleanly.
AppId={{693B5BD5-EADC-4A72-9AC3-082349B25172}
AppName=clipaz
AppVersion={#AppVersion}
AppVerName=clipaz {#AppVersion}
AppPublisher=TovCrowe
AppPublisherURL=https://github.com/TovCrowe/clipaz
AppSupportURL=https://github.com/TovCrowe/clipaz/issues
AppUpdatesURL=https://github.com/TovCrowe/clipaz/releases
DefaultDirName={autopf}\clipaz
DefaultGroupName=clipaz
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Must match APP_MUTEX_NAME in src/app_mutex.rs so Setup and Uninstall detect running instances.
AppMutex=Local\clipaz-running
CloseApplications=yes
OutputDir={#OutputDir}
OutputBaseFilename=clipaz-{#AppVersion}-windows-x64-setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName=clipaz
UninstallDisplayIcon={app}\clipaz.exe

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\clipaz.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\ffmpeg.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE-FFMPEG.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\clipaz"; Filename: "{app}\clipaz.exe"
Name: "{autodesktop}\clipaz"; Filename: "{app}\clipaz.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\clipaz.exe"; Description: "{cm:LaunchProgram,clipaz}"; Flags: nowait postinstall skipifsilent
