; Windows setup program for MailSwiftSync (Inno Setup 6).
;
; The release workflow and the engine-install smoke test both compile it:
;   ISCC /DAppVersion=1.2.3 /DSourceExe=C:\path\to\mailswiftsync.exe
;        /DOutputName=MailSwiftSync-Windows-Setup /OC:\path\to\dist
;        packaging\windows\MailSwiftSync.iss
;
; Setup installs per user (no administrator rights) into the same folder and
; under the same file name as install.ps1, and by default installs the
; qualified imapsync engine with `mailswiftsync install-engine`, so a new
; user never has to install the engine themselves.

#ifndef AppVersion
  #error Pass /DAppVersion=MAJOR.MINOR.PATCH
#endif
#ifndef SourceExe
  #error Pass /DSourceExe=<path to the built mailswiftsync.exe>
#endif
#ifndef OutputName
  #define OutputName "MailSwiftSync-Windows-Setup"
#endif
; Keep in step with QUALIFIED_IMAPSYNC_VERSION in src/engine_install.rs (a
; Rust test checks this).
#define ImapsyncVersion "2.314"

[Setup]
AppId={{E02FAE9B-0261-4B65-A3DF-233E75A7C53D}
AppName=MailSwiftSync
AppVersion={#AppVersion}
AppPublisher=Cyberducttape
DefaultDirName={localappdata}\Programs\MailSwiftSync
DefaultGroupName=MailSwiftSync
PrivilegesRequired=lowest
OutputBaseFilename={#OutputName}
Compression=lzma2
SolidCompression=yes
Uninstallable=yes
WizardStyle=modern
DisableDirPage=yes
DisableProgramGroupPage=yes
SetupIconFile=..\..\assets\icons\mailswiftsync.ico
UninstallDisplayName=MailSwiftSync
UninstallDisplayIcon={app}\mailswiftsync.exe
CloseApplications=yes

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "mailswiftsync.exe"; Flags: ignoreversion

[Icons]
Name: "{group}\MailSwiftSync"; Filename: "{app}\mailswiftsync.exe"
Name: "{autodesktop}\MailSwiftSync"; Filename: "{app}\mailswiftsync.exe"; Tasks: desktopicon

[Tasks]
Name: "engine"; Description: "Install the mail-copy engine (imapsync {#ImapsyncVersion}) from the official imapsync site, checked against its pinned SHA-256"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Run]
Filename: "{app}\mailswiftsync.exe"; Description: "Open MailSwiftSync now"; Flags: nowait postinstall skipifsilent

[Code]
// Install the engine once the program files are in place. A failure (for
// example, no internet connection) never fails setup: the app offers the
// same installation again when it opens.
procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('engine') then
  begin
    WizardForm.StatusLabel.Caption := 'Installing the mail-copy engine (imapsync {#ImapsyncVersion})...';
    WizardForm.FilenameLabel.Caption := 'Downloading from the official imapsync site. This can take a minute.';
    if not Exec(ExpandConstant('{app}\mailswiftsync.exe'), 'install-engine --yes', '',
                SW_HIDE, ewWaitUntilTerminated, ResultCode) or (ResultCode <> 0) then
      SuppressibleMsgBox('The mail-copy engine could not be installed right now, for example because this computer is offline. ' +
                         'MailSwiftSync will offer to install it again when it opens.',
                         mbInformation, MB_OK, IDOK);
  end;
end;
