; TypeFlow setup (Inno Setup 6).
;
; A standard setup wizard. It asks whether to install for the current user
; only (no admin rights, %LOCALAPPDATA%\Programs\TypeFlow) or for all users
; (Program Files, asks for admin rights).
;
; Build it with tools\build-installer.ps1, or by hand:
;   ISCC.exe /DAppVersion=0.2.3 /DAppExe=..\target\release\typeflow.exe installer\TypeFlow.iss
;
; Command line:
;   TypeFlow-Setup.exe /VERYSILENT /SUPPRESSMSGBOXES   install with no questions (just me,
;                                                      keyboards left alone)
;   add /ALLUSERS or /CURRENTUSER to choose where
;   "{app}\unins000.exe" /VERYSILENT                   uninstall with no questions (keeps
;                                                      settings and Custom words)

#ifndef AppVersion
  #error Pass the version: /DAppVersion=x.y.z
#endif
#ifndef AppExe
  #define AppExe "..\target\release\typeflow.exe"
#endif

#define AppName "TypeFlow"
#define AppExeName "typeflow.exe"

[Setup]
; Never change AppId: Windows uses it to recognise an installed TypeFlow.
AppId={{EDACAF1B-494D-4945-8C31-6B1D1B6F3925}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Sam Adeli
AppPublisherURL=https://github.com/samadeli4th-oss/TypeFlow
AppSupportURL=https://github.com/samadeli4th-oss/TypeFlow/issues
AppUpdatesURL=https://github.com/samadeli4th-oss/TypeFlow/releases
VersionInfoVersion={#AppVersion}
VersionInfoDescription={#AppName} Setup
; {autopf} is %LOCALAPPDATA%\Programs for "just me" and Program Files for all users
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=commandline dialog
LicenseFile=..\LICENSE
SetupIconFile=..\assets\icons\typeflow.ico
UninstallDisplayIcon={app}\{#AppExeName}
UninstallDisplayName={#AppName}
WizardStyle=modern
OutputDir=..\dist
OutputBaseFilename=TypeFlow-Setup-{#AppVersion}
Compression=lzma2/max
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
SetupMutex=TypeFlowSetup
; TypeFlow is closed through its own exit message (see [Code]); the Restart
; Manager is the fallback, e.g. for a copy running in another user's session.
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "keyboards"; Description: "Add the English and Persian keyboards (one is missing)"; GroupDescription: "Keyboards:"; Check: KeyboardsMissing and not WizardSilent

[Files]
Source: "{#AppExe}"; DestDir: "{app}"; DestName: "{#AppExeName}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[UninstallDelete]
; the folder may predate this setup (made by the earlier installer), and then
; Inno wouldn't remove it on its own
Type: dirifempty; Name: "{app}"

[Run]
; Keyboards belong to the user, so this runs as them even when setup has admin rights.
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; \
  Parameters: "-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command ""$l = Get-WinUserLanguageList; if (-not ($l | Where-Object LanguageTag -like 'en*')) {{ $l.Add('en-US') }; if (-not ($l | Where-Object LanguageTag -like 'fa*')) {{ $l.Add('fa-IR') }; Set-WinUserLanguageList $l -Force"""; \
  StatusMsg: "Adding the English and Persian keyboards..."; Tasks: keyboards; Flags: runhidden runasoriginaluser waituntilterminated
; Never start the keyboard-hook app with admin rights: always as the signed-in user.
; It adds itself to Start with Windows (for that user) the first time it runs.
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall runasoriginaluser

[Code]
const
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  { the uninstall entry of the earlier, self-made TypeFlow installer }
  OldUninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\TypeFlow';

function FindWindowW(ClassName, WindowName: String): HWND;
  external 'FindWindowW@user32.dll stdcall';
function RegisterWindowMessageW(Name: String): Integer;
  external 'RegisterWindowMessageW@user32.dll stdcall';

{ True when the English or the Persian keyboard is missing for this user. A
  layout's language is the low byte of its id, as TypeFlow itself reads it. }
function KeyboardsMissing(): Boolean;
var
  Names: TArrayOfString;
  Id: String;
  I: Integer;
  HasEn, HasFa: Boolean;
begin
  HasEn := False;
  HasFa := False;
  if RegGetValueNames(HKCU, 'Keyboard Layout\Preload', Names) then
    for I := 0 to GetArrayLength(Names) - 1 do
      if RegQueryStringValue(HKCU, 'Keyboard Layout\Preload', Names[I], Id) and (Length(Id) >= 2) then
      begin
        Id := Lowercase(Copy(Id, Length(Id) - 1, 2));
        if Id = '09' then HasEn := True;
        if Id = '29' then HasFa := True;
      end;
  Result := not (HasEn and HasFa);
end;

{ Asks a running TypeFlow to exit (the same as Exit in its tray menu) and
  waits up to 5 seconds for it to go. }
procedure CloseRunningTypeFlow();
var
  Msg: Integer;
  Wnd: HWND;
  Tries: Integer;
begin
  Msg := RegisterWindowMessageW('TypeFlow.Exit');
  for Tries := 1 to 33 do
  begin
    Wnd := FindWindowW('TypeFlowBubble', 'TypeFlow');
    if Wnd = 0 then
    begin
      if Tries > 1 then
        Sleep(300); { the window is gone; give the process a moment to exit }
      Exit;
    end;
    PostMessage(Wnd, Msg, 0, 0);
    Sleep(150);
  end;
end;

{ Moving from the earlier installer: remove its uninstall entry, its
  uninstaller and, when TypeFlow now goes to Program Files, its old copy. }
procedure RemoveOldInstall();
var
  Dir: String;
begin
  if not RegKeyExists(HKCU, OldUninstallKey) then
    Exit;
  if not RegQueryStringValue(HKCU, OldUninstallKey, 'InstallLocation', Dir) then
    Dir := ExpandConstant('{localappdata}\Programs\TypeFlow');
  DeleteFile(AddBackslash(Dir) + 'uninstall.exe');
  if IsAdminInstallMode then
  begin
    DeleteFile(AddBackslash(Dir) + 'typeflow.exe');
    RemoveDir(Dir);
    DeleteFile(ExpandConstant('{userprograms}\TypeFlow.lnk'));
  end;
  RegDeleteKeyIncludingSubkeys(HKCU, OldUninstallKey);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  CloseRunningTypeFlow();
  RemoveOldInstall();
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  CloseRunningTypeFlow();
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Data: String;
begin
  if CurUninstallStep = usUninstall then
    { TypeFlow writes this itself for Start with Windows }
    RegDeleteValue(HKCU, RunKey, 'TypeFlow');
  if CurUninstallStep = usPostUninstall then
  begin
    Data := ExpandConstant('{userappdata}\TypeFlow');
    if DirExists(Data) and
       (SuppressibleMsgBox('Also delete your TypeFlow settings and Custom words?' + #13#10#13#10 +
          'They are in ' + Data + '. Choose No to keep them for a later install.',
          mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES) then
      DelTree(Data, True, True, True);
  end;
end;
