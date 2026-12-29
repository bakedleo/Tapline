; Setup of the Rust version (Inno Setup 6), built by tools/package.sh:
;   ISCC /DAppVer=0.2.6 /DStageDir=... /DOutDir=... [/DUpdates] [/DTrial] installer\Tapline.iss
; It takes the place of the MSI of 0.1.x and 0.2.0 to 0.2.5: that is removed first, the settings stay.
; Going back to an MSI version: uninstall Tapline (the settings stay), then run the old installer.
;
; Trial: for tests without administrator rights. A name of its own, nothing outside its own folders, and the
; commands for services, the firewall and rights are only written to the log.

#ifndef AppVer
  #error AppVer is missing
#endif
#ifdef Trial
  #define Product "Tapline Trial"
  #ifndef OldMsi
    #define OldMsi "{A1B0C5D2-3E4F-4A6B-8C7D-9E0F1A2B3C4D}"
  #endif
#else
  #define Product "Tapline"
  #define OldMsi "{5E2B8E1C-6D0A-4C55-9A57-0B1F6F3B9C21}"
#endif

[Setup]
#ifdef Trial
AppId=TaplineTrial
PrivilegesRequired=lowest
DefaultDirName={localappdata}\TaplineTrial\app
#else
AppId={{B7D4E0A6-52C1-4F0E-9D38-6A1C4F7E2B95}
PrivilegesRequired=admin
DefaultDirName={autopf}\Tapline
#endif
AppName={#Product}
AppVersion={#AppVer}
AppVerName={#Product} {#AppVer}
AppPublisher=Zehner Software
AppPublisherURL=https://github.com/bakedleo/Tapline
AppSupportURL=https://github.com/bakedleo/Tapline/issues
AppUpdatesURL=https://github.com/bakedleo/Tapline/releases
; (without "-beta.1")
#define Dash Pos("-", AppVer)
VersionInfoVersion={#Dash ? Copy(AppVer, 1, Dash - 1) : AppVer}
VersionInfoCompany=Zehner Software
VersionInfoDescription={#Product} Setup
VersionInfoCopyright=Zehner Software, GPL-3.0
VersionInfoProductName={#Product}
VersionInfoProductVersion={#Dash ? Copy(AppVer, 1, Dash - 1) : AppVer}
DisableDirPage=yes
DisableProgramGroupPage=yes
OutputDir={#OutDir}
OutputBaseFilename={#OutName}
SetupIconFile=..\app\ui\assets\Tapline.ico
UninstallDisplayIcon={app}\Tapline.exe
UninstallDisplayName={#Product}
; (the one in the app has those of everything else, too)
LicenseFile=..\..\LICENSE
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern dynamic
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
; Tapline ends its own programs (see PrepareToInstall), and other programs never have to close.
CloseApplications=no
RestartApplications=no
RestartIfNeededByRun=no
SetupLogging=yes

[Messages]
; Inno Setup's own choices and headings, in title case like the app.
LicenseAccepted=I &Accept the Agreement
LicenseNotAccepted=I &Do Not Accept the Agreement
ReadyMemoDir=Destination Location:
ReadyMemoTasks=Additional Tasks:
CloseApplications=&Automatically Close the Applications
DontCloseApplications=&Do Not Close the Applications
YesRadio=&Yes, Restart the Computer Now
NoRadio=&No, I Will Restart the Computer Later

[Tasks]
Name: "obsplugin"; Description: "OBS Studio Plugin: adds the sources Tapline AirPlay and Tapline Video (also if OBS is installed later)"; Check: OffersPlugin
Name: "signin"; Description: "Start with Windows"

[Dirs]
Name: "{code:DataDir}"; Flags: uninsneveruninstall

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs
Source: "{#StageDir}\obs-plugin\tapline-airplay\*"; DestDir: "{code:PluginDir}"; Flags: ignoreversion recursesubdirs; Tasks: obsplugin

[InstallDelete]
; now in LICENSE.txt
Type: files; Name: "{app}\Third-Party Notices.txt"
Type: files; Name: "{app}\LICENSE-Porchlight.txt"

[Icons]
Name: "{autoprograms}\{#Product}"; Filename: "{app}\Tapline.exe"

[Registry]
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#Product}"; ValueData: """{app}\Tapline.exe"" --tray"; Tasks: signin; Flags: uninsdeletevalue; Check: ChangesStart

#ifndef Trial
[Run]
Filename: "{app}\Tapline.exe"; Description: "Start Tapline Now"; Flags: nowait postinstall skipifsilent; Check: IsWorking
#endif

[Code]
const
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
#ifdef Trial
  UninstallKey = 'TaplineTrial_is1';
#else
  UninstallKey = '{B7D4E0A6-52C1-4F0E-9D38-6A1C4F7E2B95}_is1';
#endif
  Service = 'Tapline';
  Updater = 'TaplineUpdate';
  Rule = 'Tapline AirPlay Receiver';
  FailedInstall = 1603;
  { the exit code if the new version was installed, but doesn't work; the updater then puts the old one back }
  NotWorking = 20;
  RestartNeeded = 3010;

function MsiEnumRelatedProducts(UpgradeCode: String; Reserved, Index: Cardinal; Product: String): Cardinal;
  external 'MsiEnumRelatedProductsW@msi.dll stdcall setuponly';

function DataDir(Param: String): String;
begin
#ifdef Trial
  Result := ExpandConstant('{localappdata}\TaplineTrial\data');
#else
  Result := ExpandConstant('{commonappdata}\Tapline');
#endif
end;

function PluginDir(Param: String): String;
begin
#ifdef Trial
  Result := ExpandConstant('{localappdata}\TaplineTrial\plugin');
#else
  Result := ExpandConstant('{commonappdata}\obs-studio\plugins\tapline-airplay');
#endif
end;

{ Runs a program of Windows, without a window; its exit code, or -1. }
function RunTool(Name, Params: String): Integer;
begin
#ifdef Trial
  Log('(trial) ' + Name + ' ' + Params);
  Result := 0;
#else
  if not Exec(ExpandConstant('{sys}\') + Name, Params, '', SW_HIDE, ewWaitUntilTerminated, Result) then
    Result := -1;
  Log(Name + ' ' + Params + ': ' + IntToStr(Result));
#endif
end;

function HasService(Name: String): Boolean;
begin
#ifdef Trial
  Result := False;
#else
  Result := RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\' + Name);
#endif
end;

function IsInUse(FileName: String): Boolean;
var
  Stream: TFileStream;
begin
  Result := False;
  if not FileExists(FileName) then
    Exit;
  try
    Stream := TFileStream.Create(FileName, fmOpenReadWrite or fmShareExclusive);
    Stream.Free;
  except
    Result := True;
  end;
end;

{ Ends the service, the updater and the app. }
procedure StopPrograms;
var
  Folder: String;
  Tries: Integer;
begin
  Folder := ExpandConstant('{app}\');
  RunTool('taskkill.exe', '/F /IM Tapline.exe');
  if HasService(Updater) then
    RunTool('net.exe', 'stop ' + Updater + ' /y');
  if HasService(Service) then
    RunTool('net.exe', 'stop ' + Service + ' /y');
  Tries := 0;
  while (IsInUse(Folder + 'TaplineService.exe') or IsInUse(Folder + 'Tapline.exe')) and (Tries < 50) do
  begin
    Sleep(200);
    Tries := Tries + 1;
  end;
end;

{ Removes the DLLs from before that were moved aside; those which an OBS still has stay until the next time.
  Only once the new version is there: if this fails, the updater puts its own one back. }
procedure RemoveOldPlugins(Folder: String);
var
  Found: TFindRec;
begin
  if FindFirst(Folder + '\tapline-airplay.*.old', Found) then
  try
    repeat
      DeleteFile(Folder + '\' + Found.Name);
    until not FindNext(Found);
  finally
    FindClose(Found);
  end;
end;

{ A DLL which OBS has loaded can't be replaced or deleted, but it can get another name: OBS keeps it until it
  ends, and nobody has to close OBS. }
procedure MovePluginAside(Folder: String);
var
  Dll: String;
begin
  Dll := Folder + '\tapline-airplay.dll';
  if IsInUse(Dll) then
    if not RenameFile(Dll, Folder + '\tapline-airplay.' + GetDateTimeString('yyyymmddhhnnss', #0, #0) + '.old') then
      Log(Dll + ' is in use and stays');
end;

{ Removes the MSI versions. The property tells them that another version follows: the plugin then stays in the
  portable copies of OBS. }
function RemoveMsi: String;
var
  Product: String;
  Code, Count: Integer;
begin
  Result := '';
  Count := 0;
  Product := StringOfChar(' ', 39);
  while (Count < 5) and (MsiEnumRelatedProducts('{#OldMsi}', 0, 0, Product) = 0) do
  begin
    Product := Copy(Product, 1, 38);
    Log('removing the MSI version ' + Product);
    if not Exec(ExpandConstant('{sys}\msiexec.exe'), '/x ' + Product + ' /qn /norestart UPGRADINGPRODUCTCODE=' +
      Product, '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Code := FailedInstall;
    Log('msiexec: ' + IntToStr(Code));
    if (Code <> 0) and (Code <> RestartNeeded) then
    begin
      Result := 'The earlier version of Tapline can''t be removed (Windows Installer says ' + IntToStr(Code) +
        '). Please uninstall it in the settings of Windows, then run this again. Your Tapline settings stay.';
      Exit;
    end;
    Product := StringOfChar(' ', 39);
    Count := Count + 1;
  end;
end;

var
  LeavesOutPlugin, IsUpdate, HasShownStart: Boolean;

{ Without a window, over an MSI version: a plugin that was left out there stays out. (The updater may have moved
  the DLL aside, but not its other files.) }
function InitializeSetup: Boolean;
var
  Product: String;
begin
  Product := StringOfChar(' ', 39);
  LeavesOutPlugin := WizardSilent and (MsiEnumRelatedProducts('{#OldMsi}', 0, 0, Product) = 0) and
    not FileExists(PluginDir('') + '\data\manifest.json');
  IsUpdate := RegKeyExists(HKA, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\' + UninstallKey);
  Result := True;
end;

{ The app has this switch, too: an update without a window leaves it as it is. }
function ChangesStart: Boolean;
begin
  Result := not (WizardSilent and IsUpdate);
end;

{ The box shows how it is now, not what was picked the last time. }
procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID <> wpSelectTasks) or not IsUpdate or HasShownStart then
    Exit;
  HasShownStart := True;
  if RegValueExists(HKA, RunKey, '{#Product}') then
    WizardSelectTasks('signin')
  else
    WizardSelectTasks('!signin');
end;

function OffersPlugin: Boolean;
begin
  Result := not LeavesOutPlugin;
end;

{ Why a program of this version doesn't run on this PC, or nothing. An antivirus program may block it, also a moment
  after its start, or it needs something that this Windows doesn't have. }
function WhyNotRunning(Name, Path: String): String;
var
  Code: Integer;
begin
  Result := '';
  if not Exec(Path, '--check', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Result := Name + ' can''t be started: ' + SysErrorMessage(Code)
  else if Code <> 0 then
    Result := Format('%s doesn''t run (%.8x)', [Name, Code])
  else
  begin
    Sleep(3000);
    if not FileExists(Path) then
      Result := Name + ' was removed at once';
  end;
  if Result <> '' then
    Log(Result);
end;

function WhyNoneRuns(Folder: String): String;
begin
  Result := WhyNotRunning('Tapline.exe', Folder + '\Tapline.exe');
  if Result = '' then
    Result := WhyNotRunning('TaplineService.exe', Folder + '\TaplineService.exe');
end;

{ Tries the programs before anything is changed: the version that is installed keeps running if they don't work. }
function WhyNotHere: String;
begin
  try
    ExtractTemporaryFile('Tapline.exe');
    ExtractTemporaryFile('TaplineService.exe');
    Result := WhyNoneRuns(ExpandConstant('{tmp}'));
  except
    Result := GetExceptionMessage;
    Log(Result);
  end;
  if Result <> '' then
    Result := 'Tapline {#AppVer} doesn''t work on this PC, so nothing was changed.' + #13#10 + #13#10 + Result + #13#10 + #13#10 +
      'If an antivirus program has blocked it, you find that in its history (Windows Security: ' +
      'Protection history).';
end;

var
  Problem: String;

function IsWorking: Boolean;
begin
  Result := Problem = '';
end;

function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if not IsWorking then
    Result := NotWorking;
end;

{ The same with the installed programs. }
procedure CheckInstalled;
begin
  Problem := WhyNoneRuns(ExpandConstant('{app}'));
  if IsWorking then
    Exit;
  { the updater puts the version from before back if there is no app }
  if WizardSilent then
    DeleteFile(ExpandConstant('{app}\Tapline.exe'))
  else
    MsgBox('Tapline {#AppVer} is installed, but it doesn''t work on this PC.' + #13#10 + #13#10 + Problem + #13#10 + #13#10 +
      'If an antivirus program has blocked it, you find that in its history (Windows Security: Protection history). ' +
      'You can run the installer of the version from before: your settings stay.', mbError, MB_OK);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := WhyNotHere;
  if Result <> '' then
    Exit;
  StopPrograms;
  MovePluginAside(PluginDir(''));
  MovePluginAside(PluginDir('') + '\bin\64bit');
  Result := RemoveMsi;
end;

function Quoted(Text: String): String;
begin
  Result := '"' + Text + '"';
end;

{ Makes the service, or sets it up again. After a removal Windows may keep the old one for a moment. }
function SetUpService(Name, Settings: String): Integer;
var
  Tries: Integer;
begin
  for Tries := 1 to 20 do
  begin
    if HasService(Name) then
      Result := RunTool('sc.exe', 'config ' + Name + ' ' + Settings)
    else
      Result := RunTool('sc.exe', 'create ' + Name + ' ' + Settings);
    if Result = 0 then
      Exit;
    Sleep(500);
  end;
end;

procedure SetUpSystem;
var
  Path, Settings: String;
  Code: Integer;
begin
  Path := ExpandConstant('{app}\TaplineService.exe');
  Settings := 'binPath= "\"' + Path + '\"" type= own start= delayed-auto error= normal depend= AudioSrv/Dnscache ' +
    'obj= "NT SERVICE\' + Service + '" DisplayName= "Tapline AirPlay Receiver"';
  Code := SetUpService(Service, Settings);
  if Code <> 0 then
    SuppressibleMsgBox('The Tapline service can''t be set up (sc.exe says ' + IntToStr(Code) + '). ' +
      'Restart Windows and run this again.', mbError, MB_OK, IDOK);
  RunTool('sc.exe', 'description ' + Service + ' "Receives music, screens and videos by AirPlay for this PC and for OBS Studio."');
  RunTool('sc.exe', 'failure ' + Service + ' reset= 86400 actions= restart/5000/restart/5000/restart/5000');
  { the signed-in users may start and stop the service (RP and WP for IU, the rest is Windows' default) }
  RunTool('sc.exe', 'sdset ' + Service + ' D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)' +
    '(A;;CCLCSWRPWPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)');
  RunTool('icacls.exe', Quoted(DataDir('')) + ' /grant "NT SERVICE\' + Service + ':(OI)(CI)M"');
#ifdef Updates
  { the updater: the Tapline service (S-1-5-80-750156588-...) may start it and nothing more }
  SetUpService(Updater, 'binPath= "\"' + Path + '\" --update-service" type= own start= demand error= normal ' +
    'obj= LocalSystem DisplayName= "Tapline Updater"');
  RunTool('sc.exe', 'description ' + Updater + ' "Installs verified Tapline updates when the Tapline service asks for it."');
  RunTool('sc.exe', 'sdset ' + Updater + ' D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)' +
    '(A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)' +
    '(A;;CCLCSWRPLORC;;;S-1-5-80-750156588-2173544015-1776802976-2475103129-2285794173)');
#else
  if HasService(Updater) then
    RunTool('sc.exe', 'delete ' + Updater);
#endif
  RunTool('netsh.exe', 'advfirewall firewall delete rule name="' + Rule + '"');
  RunTool('netsh.exe', 'advfirewall firewall add rule name="' + Rule + '" dir=in action=allow profile=private ' +
    'program=' + Quoted(Path) + ' description="AirPlay (RAOP/AirPlay 2 RTSP, audio, video, timing, PTP) and mDNS for Tapline."');
  RunTool('sc.exe', 'start ' + Service);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep <> ssPostInstall then
    Exit;
  SetUpSystem;
  RemoveOldPlugins(PluginDir(''));
  RemoveOldPlugins(PluginDir('') + '\bin\64bit');
  { a box that was ticked the last time and isn't any more }
  if not WizardIsTaskSelected('obsplugin') then
    DelTree(PluginDir(''), True, True, True);
  if ChangesStart and not WizardIsTaskSelected('signin') then
    RegDeleteValue(HKA, RunKey, '{#Product}');
  CheckInstalled;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    { the plugin in portable copies of OBS: with the rights of a normal user, who can change that list }
    RunTool('runas.exe', '/trustlevel:0x20000 "\"' + ExpandConstant('{app}\Tapline.exe') +
      '\" --obs-plugin remove-portable-all"');
#ifndef Trial
    Sleep(1500);
#endif
    StopPrograms;
    RunTool('sc.exe', 'delete ' + Service);
    { (the app may have made it) }
    RegDeleteValue(HKA, RunKey, '{#Product}');
    if HasService(Updater) then
      RunTool('sc.exe', 'delete ' + Updater);
    RunTool('netsh.exe', 'advfirewall firewall delete rule name="' + Rule + '"');
    RemoveOldPlugins(PluginDir(''));
    RemoveOldPlugins(PluginDir('') + '\bin\64bit');
    MovePluginAside(PluginDir(''));
    MovePluginAside(PluginDir('') + '\bin\64bit');
  end;
  if (CurUninstallStep = usPostUninstall) and not UninstallSilent then
    if MsgBox('Keep your Tapline settings (receivers, passwords, Apple Home, colors)?' + #13#10 + #13#10 +
      'Choose Yes if you might install Tapline again, also an earlier version.', mbConfirmation, MB_YESNO) = IDNO then
    begin
      DelTree(DataDir(''), True, True, True);
#ifndef Trial
      DelTree(ExpandConstant('{localappdata}\Tapline'), True, True, True);
#endif
    end;
end;
