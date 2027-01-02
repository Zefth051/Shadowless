; Built by tools/release/windows/Build-Release.ps1, which passes the version in version.env.
#if !Defined(AppVersion) || !Defined(SourceDir) || !Defined(OutputDir)
  #error Pass /DAppVersion, /DSourceDir and /DOutputDir to ISCC.
#endif
#if Ver < EncodeVer(7,1,0,0)
  #error Inno Setup 7.1 or newer is required to upgrade the 0.3.3 uninstaller.
#endif

#define AppExe "Shadowless.exe"
#define LegacyAppId "2D73D6F3-6F70-4825-9287-5FEB3AF9172D"
#define VcRuntimeMinimum "14.44.0.0"
#define VcRedistUrl "https://aka.ms/vc14/vc_redist.x64.exe"

[Setup]
AppId={{{#LegacyAppId}}
; Exclude the old uninstaller's data deletion and unconditional Run cleanup.
UninstallLogMode=overwrite
AppName=Shadowless
AppVersion={#AppVersion}
AppVerName=Shadowless {#AppVersion}
AppPublisher=Shadowless contributors
VersionInfoVersion={#AppVersion}
DefaultDirName={autopf}\Shadowless
DefaultGroupName=Shadowless
UsePreviousAppDir=yes
UsePreviousGroup=no
DisableWelcomePage=no
DisableDirPage=no
DisableProgramGroupPage=yes
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
OutputDir={#OutputDir}
OutputBaseFilename=Shadowless-{#AppVersion}-Setup-win-x64
SetupIconFile=..\assets\Shadowless.ico
UninstallDisplayIcon={app}\{#AppExe}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern dark
; One picture per DPI scale, drawn by tools/release/windows/New-WizardImages.ps1. ??? leaves the small ones out.
WizardImageFile=images\wizard-???.png
WizardSmallImageFile=images\wizard-small-*.png
CloseApplications=yes
RestartApplications=no

[InstallDelete]
; Remove the obsolete OBS/.NET engine directory when upgrading from an older 0.1.0/0.4.0 build.
Type: filesandordirs; Name: "{app}\engine"
; The 0.3 package put its application executable and dependencies under runtime.
Type: filesandordirs; Name: "{app}\runtime"; Check: ShouldCleanLegacyArtifacts
Type: files; Name: "{app}\ExportDiagnostics.cmd"; Check: ShouldCleanLegacyArtifacts
Type: files; Name: "{app}\docs\AI_DEVELOPMENT.md"; Check: IsLegacyDocs
Type: files; Name: "{app}\docs\DEPENDENCY_AUDIT.md"; Check: IsLegacyDocs
Type: files; Name: "{app}\docs\FEATURES.md"; Check: IsLegacyDocs
Type: files; Name: "{app}\docs\LICENSE"; Check: IsLegacyDocs
Type: files; Name: "{app}\docs\LOCAL_DIAGNOSTICS.md"; Check: IsLegacyDocs
Type: files; Name: "{app}\docs\README.md"; Check: IsLegacyDocs
Type: files; Name: "{app}\docs\THIRD_PARTY_NOTICES.md"; Check: IsLegacyDocs
Type: filesandordirs; Name: "{app}\docs\licenses"; Check: IsLegacyDocs
Type: dirifempty; Name: "{app}\docs"; Check: IsLegacyDocs

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs

[Tasks]
Name: "startmenuicon"; Description: "Create a Start Menu shortcut"; GroupDescription: "{cm:AdditionalIcons}"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Icons]
Name: "{autoprograms}\Shadowless"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; IconFilename: "{app}\{#AppExe}"; Tasks: startmenuicon
Name: "{autodesktop}\Shadowless"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; IconFilename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "Launch Shadowless"; Flags: nowait postinstall skipifsilent

[Code]
const
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  LegacyUninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{{#LegacyAppId}}_is1';
  VcRuntimeKey = 'SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64';
  VcRuntimeMinimum = '{#VcRuntimeMinimum}';
  VcRuntimeMinimumPacked = {#StrToVersion(VcRuntimeMinimum)};
  VcRedistUrl = '{#VcRedistUrl}';
  VcRedistName = 'vc_redist.x64.exe';
  VcCancelled = 'Microsoft Visual C++ Redistributable installation was cancelled. Setup stopped before installing Shadowless.';

var
  CleanLegacyArtifacts: Boolean;
  LegacyGroup: String;
  VcRuntimePage: TInputOptionWizardPage;
  VcRestartNeeded: Boolean;

function VcManualDownload: String;
begin
  Result := 'Download the Microsoft Visual C++ Redistributable (x64) version ' +
    VcRuntimeMinimum + ' or later from Microsoft:' + #13#10 + VcRedistUrl;
end;

function HasVcRuntimeInView(RootKey: Integer): Boolean;
var
  Installed, Major, Minor, Build: Cardinal;
begin
  Result := False;
  if RegQueryDWordValue(RootKey, VcRuntimeKey, 'Installed', Installed) and (Installed = 1) and
    RegQueryDWordValue(RootKey, VcRuntimeKey, 'Major', Major) and
    RegQueryDWordValue(RootKey, VcRuntimeKey, 'Minor', Minor) and
    RegQueryDWordValue(RootKey, VcRuntimeKey, 'Bld', Build) and
    (Major <= 65535) and (Minor <= 65535) and (Build <= 65535) then
    Result := ComparePackedVersion(PackVersionComponents(Major, Minor, Build, 0),
      VcRuntimeMinimumPacked) >= 0;
end;

function HasVcRuntime: Boolean;
begin
  Result := HasVcRuntimeInView(HKLM64) or HasVcRuntimeInView(HKLM32);
end;

procedure InitializeWizard;
begin
  VcRuntimePage := CreateInputOptionPage(wpSelectTasks, 'Microsoft Visual C++ Redistributable',
    'Shadowless needs the Microsoft Visual C++ Redistributable (x64).',
    'Setup can download version ' + VcRuntimeMinimum + ' or later from Microsoft and run it. ' +
    'Windows may ask for administrator approval to install the runtime.', False, False);
  VcRuntimePage.Add('Download and install the Microsoft Visual C++ Redistributable');
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := (PageID = VcRuntimePage.ID) and (WizardSilent or HasVcRuntime);
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if (CurPageID = VcRuntimePage.ID) and not WizardSilent and
    not VcRuntimePage.Values[0] and not HasVcRuntime then
  begin
    // ISPP treats a line that starts with # as a directive: keep character codes off the start of a line.
    MsgBox('Select the checkbox to download and install the runtime, or click Cancel to exit Setup.' + #13#10#13#10 +
      VcManualDownload, mbInformation, MB_OK);
    Result := False;
  end;
end;

function VerifyVcRedist: Boolean;
var
  Command: String;
  ResultCode: Integer;
begin
  { Exec passes the temporary directory as the working directory, outside the script text. }
  Command := '-NoProfile -NonInteractive -Command "& { param($name) ' +
    '$ErrorActionPreference = ''Stop''; ' +
    '$path = Join-Path (Get-Location).ProviderPath $name; ' +
    '$signature = Get-AuthenticodeSignature -LiteralPath $path; ' +
    'if ($signature.Status -ne ''Valid'' -or ' +
    '$signature.SignerCertificate.Subject -notmatch ''(?:^|,\s*)O=Microsoft Corporation(?:,|$)'') { exit 1 }; ' +
    '$version = [version]([System.Diagnostics.FileVersionInfo]::GetVersionInfo($path).ProductVersion); ' +
    'if ($null -eq $version -or $version -lt [version]''' + VcRuntimeMinimum + ''') { exit 2 }; ' +
    'exit 0 } ''' + VcRedistName + '''"';
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    Command, ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
  if not Result then
    Log('Visual C++ Redistributable signature or version verification failed (' + IntToStr(ResultCode) + ').');
end;

function PrepareVcRuntime: String;
var
  FileName: String;
  ResultCode: Integer;
begin
  Result := '';
  if HasVcRuntime then
    Exit;
  if WizardSilent then
  begin
    Log('Microsoft Visual C++ Redistributable (x64) ' + VcRuntimeMinimum +
      ' or later is required. Silent Setup is continuing without the runtime.');
    Exit;
  end;
  if not VcRuntimePage.Values[0] then
  begin
    Result := VcManualDownload;
    Exit;
  end;

  FileName := ExpandConstant('{tmp}\') + VcRedistName;
  try
    try
      DownloadTemporaryFile(VcRedistUrl, VcRedistName, '', nil);
    except
      Log('Visual C++ Redistributable download failed: ' + GetExceptionMessage);
      if MsgBox('Setup could not download the Microsoft Visual C++ Redistributable.' + #13#10#13#10 +
        VcManualDownload + #13#10#13#10 +
        'Continue installing Shadowless? It will only start after you install the runtime.',
        mbConfirmation, MB_YESNO or MB_DEFBUTTON2) <> IDYES then
        Result := 'Setup stopped before installing Shadowless. ' + VcManualDownload;
      Exit;
    end;
    if not VerifyVcRedist then
    begin
      Result := 'Setup could not verify the Microsoft Visual C++ Redistributable. ' + VcManualDownload;
      Exit;
    end;
    if HasVcRuntime then
      Exit;
    if not ShellExec('open', FileName, '/install /passive /norestart', ExpandConstant('{tmp}'),
      SW_SHOWNORMAL, ewWaitUntilTerminated, ResultCode) then
    begin
      if ResultCode = 1223 then
        Result := VcCancelled
      else
        Result := 'Setup could not start the Microsoft Visual C++ Redistributable (' +
          IntToStr(ResultCode) + '). ' + VcManualDownload;
      Exit;
    end;
    Log('Visual C++ Redistributable exit code: ' + IntToStr(ResultCode));
    { The bootstrapper can wrap Win32 error codes in an HRESULT. }
    if (Cardinal(ResultCode) and $FFFF0000) = $80070000 then
      ResultCode := ResultCode and $FFFF;
    case ResultCode of
      0, 1638: Result := '';
      3010, 1641: VcRestartNeeded := True;
      1602, 1223: Result := VcCancelled;
    else
      Result := 'Microsoft Visual C++ Redistributable installation failed (' +
        IntToStr(ResultCode) + '). ' + VcManualDownload;
    end;
  finally
    DeleteFile(FileName);
  end;
end;

function NeedRestart: Boolean;
begin
  Result := VcRestartNeeded;
end;

function ShouldCleanLegacyArtifacts: Boolean;
begin
  Result := CleanLegacyArtifacts;
end;

function IsLegacyDocs: Boolean;
var
  Entry: TFindRec;
begin
  Result := False;
  if CleanLegacyArtifacts and FindFirst(ExpandConstant('{app}\docs'), Entry) then
  begin
    Result := (Entry.Attributes and FILE_ATTRIBUTE_REPARSE_POINT) = 0;
    FindClose(Entry);
  end;
end;

{ 0.3's --shutdown-existing can exit 0 although it never got the single-instance mutex (it returns through
  Shutdown() before its failure code applies), so exit code 0 alone does not prove 0.3 stopped. Replacing files,
  or letting Restart Manager kill it, while 0.3 still finalizes a replay could lose that clip. }
function LegacyProcessCount(const Exe: String): Integer;
var
  Locator, Service, Found: Variant;
  Query: String;
begin
  Query := Exe;
  StringChangeEx(Query, '\', '\\', True);
  StringChangeEx(Query, '''', '\''', True);
  try
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Service := Locator.ConnectServer('.', 'root\CIMV2');
    Found := Service.ExecQuery('SELECT ProcessId FROM Win32_Process WHERE ExecutablePath = ''' + Query + '''');
    Result := Found.Count;
  except
    { WMI unavailable: keep the previous behaviour (trust the helper's exit code) and record it in the Setup log. }
    Log('Could not query running Shadowless 0.3 processes: ' + GetExceptionMessage);
    Result := 0;
  end;
end;

function LegacyStopped(const Exe: String): Boolean;
var
  Tries: Integer;
begin
  { the old process may need a moment to exit after releasing its mutex }
  for Tries := 1 to 40 do
  begin
    if LegacyProcessCount(Exe) = 0 then
    begin
      Result := True;
      Exit;
    end;
    Sleep(500);
  end;
  Result := False;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  InstallDir, LegacyExe, InstalledVersion: String;
  LegacyLayout: Boolean;
  ResultCode: Integer;
begin
  Result := '';
  CleanLegacyArtifacts := False;
  LegacyGroup := '';
  InstallDir := '';
  if RegKeyExists(HKCU, LegacyUninstallKey) then
  begin
    if not RegQueryStringValue(HKCU, LegacyUninstallKey, 'Inno Setup: App Path', InstallDir) then
    begin
      Result := 'Setup could not read the registered Shadowless program directory.';
      Exit;
    end;
  end
  else if RegKeyExists(HKLM, LegacyUninstallKey) then
  begin
    if not RegQueryStringValue(HKLM, LegacyUninstallKey, 'Inno Setup: App Path', InstallDir) then
    begin
      Result := 'Setup could not read the registered Shadowless program directory.';
      Exit;
    end;
  end;
  { A /DIR override on an existing install must not leave the previous uninstall log active. }
  if (InstallDir <> '') and
    (CompareText(RemoveBackslashUnlessRoot(InstallDir), RemoveBackslashUnlessRoot(WizardDirValue)) <> 0) then
  begin
    Result := 'Setup must use the registered Shadowless program directory for an upgrade.';
    Exit;
  end;

  Result := PrepareVcRuntime;
  if Result <> '' then
    Exit;

  LegacyExe := ExpandConstant('{app}\{#AppExe}');
  { The 0.4 launcher uses a different command. Restart Manager handles 0.4 reruns. }
  LegacyLayout := not FileExists(ExpandConstant('{app}\runtime\shadowless-core.exe')) and
    not FileExists(ExpandConstant('{app}\shadowless-core-proto.exe'));
  if FileExists(LegacyExe) and LegacyLayout then
    if not Exec(LegacyExe, '--shutdown-existing', ExpandConstant('{app}'),
      SW_HIDE, ewWaitUntilTerminated, ResultCode) or (ResultCode <> 0) or not LegacyStopped(LegacyExe) then
    begin
      Result := 'Shadowless 0.3 is still busy. Wait for replay saving to finish, then retry.';
      Exit;
    end;

  CleanLegacyArtifacts := LegacyLayout and
    RegQueryStringValue(HKCU, LegacyUninstallKey, 'DisplayVersion', InstalledVersion) and
    (Pos('0.3.', InstalledVersion) = 1);
  if CleanLegacyArtifacts then
    RegQueryStringValue(HKCU, LegacyUninstallKey, 'Inno Setup: Icon Group', LegacyGroup);
end;

procedure RemoveLegacyShortcut(const Path: String);
var
  Shell, Shortcut: Variant;
  Target, Arguments: String;
begin
  if not FileExists(Path) then
    Exit;
  try
    Shell := CreateOleObject('WScript.Shell');
    Shortcut := Shell.CreateShortcut(Path);
    Target := Shortcut.TargetPath;
    Arguments := Shortcut.Arguments;
    if (CompareText(Target, ExpandConstant('{app}\{#AppExe}')) = 0) and (Arguments = '') then
      if not DeleteFile(Path) then
        Log('Could not remove legacy Shadowless shortcut: ' + Path);
  except
    Log('Could not read legacy Shadowless shortcut ' + Path + ': ' + GetExceptionMessage);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Programs, MenuShortcut: String;
begin
  if (CurStep <> ssInstall) or not CleanLegacyArtifacts then
    Exit;
  RemoveLegacyShortcut(ExpandConstant('{autodesktop}\Shadowless.lnk'));
  if LegacyGroup <> '' then
  begin
    Programs := AddBackslash(ExpandConstant('{userprograms}'));
    MenuShortcut := ExpandFileName(Programs + LegacyGroup + '\Shadowless.lnk');
    { The new Icons entry replaces and owns the link when the group is shared. }
    if (CompareText(Copy(MenuShortcut, 1, Length(Programs)), Programs) = 0) and
      (CompareText(MenuShortcut, ExpandConstant('{group}\Shadowless.lnk')) <> 0) then
      RemoveLegacyShortcut(MenuShortcut);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RunValue: String;
begin
  if CurUninstallStep = usUninstall then
    if RegQueryStringValue(HKCU, RunKey, 'Shadowless', RunValue) then
      if CompareText(Trim(RunValue), ExpandConstant('"{app}\{#AppExe}" --background')) = 0 then
        RegDeleteValue(HKCU, RunKey, 'Shadowless');
end;
