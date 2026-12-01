; docdrop installer (Inno Setup 6). Built by .github/workflows/release.yml:
;
;   iscc /DAppVersion=0.1.0 /DBinDir=..\target\release /DWinFspMsi=<path to winfsp .msi> installer\docdrop.iss
;
; Installs docdrop (the tray app and the docdrop command), and WinFsp if it isn't installed yet:
; WinFsp is the driver that lets docdrop show a device as a drive. It needs admin rights, so the
; installer does too.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef BinDir
  #define BinDir "..\target\release"
#endif
#ifndef WinFspMsi
  #error Pass /DWinFspMsi=<path to the WinFsp .msi>
#endif

[Setup]
AppId={{6F4B2C1E-8D3A-4E7B-9C51-2D0A7E3F9B14}
AppName=docdrop
AppVersion={#AppVersion}
AppVerName=docdrop {#AppVersion}
AppPublisher=docdrop
AppPublisherURL=https://github.com/the-database/docdrop
DefaultDirName={autopf}\docdrop
DefaultGroupName=docdrop
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
OutputDir=..\target\installer
OutputBaseFilename=docdrop-{#AppVersion}-setup
SetupIconFile=..\crates\docdrop-mount\assets\docdrop.ico
UninstallDisplayIcon={app}\docdrop-tray.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
LicenseFile=..\LICENSE
; The tray app holds its exe open: close it to upgrade or uninstall.
CloseApplications=force
RestartApplications=no

[Tasks]
Name: "startup"; Description: "Start docdrop when I sign in to Windows"

[Files]
Source: "{#BinDir}\docdrop-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\docdrop.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#WinFspMsi}"; DestDir: "{tmp}"; DestName: "winfsp.msi"; Flags: deleteafterinstall; Check: NeedsWinFsp

[Icons]
Name: "{autoprograms}\docdrop"; Filename: "{app}\docdrop-tray.exe"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "docdrop"; \
  ValueData: """{app}\docdrop-tray.exe"" --startup"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "msiexec.exe"; Parameters: "/i ""{tmp}\winfsp.msi"" /qn /norestart"; \
  StatusMsg: "Installing WinFsp (lets docdrop show your iPad as a drive)…"; Flags: waituntilterminated; Check: NeedsWinFsp
Filename: "{app}\docdrop-tray.exe"; Description: "Start docdrop now"; \
  Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
Filename: "taskkill.exe"; Parameters: "/im docdrop-tray.exe /f"; Flags: runhidden; RunOnceId: "StopTray"

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\docdrop"

[Code]
function NeedsWinFsp: Boolean;
var
  Dir: String;
begin
  Result := not (RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', Dir)
    and FileExists(AddBackslash(Dir) + 'bin\winfsp-x64.dll'));
end;

// docdrop gives its drives an icon through the registry while they're mounted. The tray clears
// those when it quits, but not when it's ended by force: clear any left behind.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  L: Integer;
  Key, Icon: String;
begin
  if CurUninstallStep = usPostUninstall then
    for L := Ord('D') to Ord('Z') do
    begin
      Key := 'Software\Classes\Applications\Explorer.exe\Drives\' + Chr(L);
      if RegQueryStringValue(HKCU, Key + '\DefaultIcon', '', Icon) and (Pos('docdrop-tray.exe', Lowercase(Icon)) > 0) then
        RegDeleteKeyIncludingSubkeys(HKCU, Key);
    end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpFinished then
    WizardForm.FinishedLabel.Caption := WizardForm.FinishedLabel.Caption + #13#10#13#10 +
      'docdrop also needs Apple Devices from the Microsoft Store (or iTunes), which installs ' +
      'Apple''s USB driver. Connect your iPad or iPhone and it shows up as a drive.';
end;
