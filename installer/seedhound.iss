; Per-user installer: no administrator rights needed.
; ISCC.exe /DAppVersion=0.1.0 /DExe=C:\path\to\seedhound.exe installer\seedhound.iss
#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef Exe
  #define Exe "..\target\release\seedhound.exe"
#endif

[Setup]
AppId={{0A0B8C52-5D0C-4C52-9B0E-7A4B0E5D7C31}
AppName=Seedhound
AppVersion={#AppVersion}
AppPublisher=Seedhound contributors
DefaultDirName={autopf}\Seedhound
DisableProgramGroupPage=yes
DisableDirPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=Seedhound-Setup-{#AppVersion}
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\seedhound.exe
LicenseFile=..\LICENSE
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Tasks]
Name: desktopicon; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "{#Exe}"; DestDir: "{app}"; DestName: "seedhound.exe"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\vendor\librqbit\LICENSE"; DestDir: "{app}"; DestName: "LICENSE-librqbit.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Seedhound"; Filename: "{app}\seedhound.exe"
Name: "{autodesktop}\Seedhound"; Filename: "{app}\seedhound.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\seedhound.exe"; Description: "Start Seedhound"; Flags: nowait postinstall skipifsilent
