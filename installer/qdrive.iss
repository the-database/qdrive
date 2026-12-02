; qdrive installer (Inno Setup 6). Built by .github/workflows/release.yml:
;
;   iscc /DAppVersion=0.1.0 /DBinDir=..\target\release /DWinFspMsi=<path to winfsp .msi> installer\qdrive.iss
;
; Installs qdrive (the tray app and the qdrive command), and WinFsp if it isn't installed yet:
; WinFsp is the driver that lets qdrive show a device as a drive. It needs admin rights, so the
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
AppName=qdrive
AppVersion={#AppVersion}
AppVerName=qdrive {#AppVersion}
AppPublisher=qdrive
AppPublisherURL=https://github.com/the-database/qdrive
DefaultDirName={autopf}\qdrive
; qdrive was called docdrop, under this same AppId: install to the new folder, not the old one.
UsePreviousAppDir=no
DefaultGroupName=qdrive
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
OutputDir=..\target\installer
OutputBaseFilename=qdrive-{#AppVersion}-setup
SetupIconFile=..\crates\qdrive-mount\assets\qdrive.ico
UninstallDisplayIcon={app}\qdrive-tray.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
LicenseFile=..\LICENSE
; The tray app holds its exe open: close it to upgrade or uninstall.
CloseApplications=force
RestartApplications=no

[InstallDelete]
; What docdrop (qdrive's old name) left behind.
Type: filesandordirs; Name: "{autopf}\docdrop"

[Tasks]
Name: "startup"; Description: "Start qdrive when I sign in to Windows"

[Files]
Source: "{#BinDir}\qdrive-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\qdrive.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#WinFspMsi}"; DestDir: "{tmp}"; DestName: "winfsp.msi"; Flags: deleteafterinstall; Check: NeedsWinFsp

[Icons]
Name: "{autoprograms}\qdrive"; Filename: "{app}\qdrive-tray.exe"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "qdrive"; \
  ValueData: """{app}\qdrive-tray.exe"" --startup"; Flags: uninsdeletevalue; Tasks: startup

; docdrop's start-at-sign-in entry would start the old app next to the new one.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "docdrop"; \
  Flags: deletevalue

[Run]
Filename: "msiexec.exe"; Parameters: "/i ""{tmp}\winfsp.msi"" /qn /norestart"; \
  StatusMsg: "Installing WinFsp (lets qdrive show your iPad as a drive)…"; Flags: waituntilterminated; Check: NeedsWinFsp
Filename: "{app}\qdrive-tray.exe"; Description: "Start qdrive now"; \
  Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
Filename: "taskkill.exe"; Parameters: "/im qdrive-tray.exe /f"; Flags: runhidden; RunOnceId: "StopTray"

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\qdrive"

[Code]
// docdrop (qdrive's old name) may be running from its own folder, which gets deleted.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Exec('taskkill.exe', '/im docdrop-tray.exe /f', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;

function NeedsWinFsp: Boolean;
var
  Dir: String;
begin
  Result := not (RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', Dir)
    and FileExists(AddBackslash(Dir) + 'bin\winfsp-x64.dll'));
end;

// qdrive gives its drives an icon through the registry while they're mounted. The tray clears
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
      if RegQueryStringValue(HKCU, Key + '\DefaultIcon', '', Icon) and
        ((Pos('qdrive-tray.exe', Lowercase(Icon)) > 0) or (Pos('docdrop-tray.exe', Lowercase(Icon)) > 0)) then
        RegDeleteKeyIncludingSubkeys(HKCU, Key);
    end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpFinished then
    WizardForm.FinishedLabel.Caption := WizardForm.FinishedLabel.Caption + #13#10#13#10 +
      'qdrive also needs Apple Devices from the Microsoft Store (or iTunes), which installs ' +
      'Apple''s USB driver. Connect your iPad or iPhone and it shows up as a drive.';
end;
