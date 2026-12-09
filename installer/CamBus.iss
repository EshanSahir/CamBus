; CamBus Production Installer Script (Inno Setup 6)
; Compiles staged CamBus release binaries into a dual-mode (Client + Server)
; Windows 10/11 x64 installer with side-by-side x64/x86 DirectShow COM registration,
; scoped Windows Firewall + qWave QoS configuration, and optional user-data wipe.

#ifndef AppVersion
  #define AppVersion "0.2.1"
#endif

#ifndef StageDir
  #define StageDir "..\dist\CamBus-" + AppVersion + "-win64-staging"
#endif

#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

#define AppName "CamBus"
#define AppPublisher "CamBus Contributors"
#define AppURL "https://github.com/EshanSahir/CamBus"

[Setup]
AppId={{7E29B6C4-3B51-4F2A-9D8E-6C1A0B4F8E21}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}
DefaultDirName={commonpf}\CamBus
DefaultGroupName=CamBus
AllowNoIcons=yes
LicenseFile={#StageDir}\EULA.txt
InfoBeforeFile={#StageDir}\PRIVACY.md
OutputDir={#OutputDir}
OutputBaseFilename=CamBus-{#AppVersion}-Setup-x64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=admin
#if VER >= 0x06030000
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#else
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
#endif
; Enforce single-instance shutdown before file replacement / uninstall
AppMutex=Local\CamBusClientSingleInstance,Local\CamBusServerSingleInstance
CloseApplications=yes
CloseApplicationsFilter=*.exe,*.dll
RestartApplications=yes
UninstallDisplayIcon={app}\cambus-server.exe
UninstallDisplayName={#AppName} {#AppVersion}
VersionInfoVersion={#AppVersion}.0
VersionInfoProductName={#AppName}
VersionInfoProductVersion={#AppVersion}
VersionInfoDescription=CamBus Low-Latency Local Virtual Camera Installer
ChangesEnvironment=no

#ifdef SignToolName
SignTool={#SignToolName}
SignedUninstaller=yes
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Types]
Name: "full"; Description: "Full installation (Server Host + Client Webcam Sender)"
Name: "server"; Description: "Server Host only (Virtual Camera Receiver & DirectShow)"
Name: "client"; Description: "Client Sender only (Physical Webcam Capture)"
Name: "custom"; Description: "Custom installation"; Flags: iscustom

[Components]
Name: "core"; Description: "Documentation, License, and Notices"; Types: full server client custom; Flags: fixed
Name: "server"; Description: "CamBus Server (Virtual Camera Host & x64/x86 DirectShow Filters)"; Types: full server
Name: "client"; Description: "CamBus Client (Physical Webcam Capture & Streamer)"; Types: full client
Name: "netcfg"; Description: "Configure Scoped Windows Firewall Rules & qWave QoS (DSCP 34)"; Types: full server client

[Tasks]
Name: "desktopicon_server"; Description: "Create a &Desktop shortcut for CamBus Server"; GroupDescription: "Additional shortcuts:"; Components: server; Flags: unchecked
Name: "desktopicon_client"; Description: "Create a Desktop shortcut for CamBus &Client"; GroupDescription: "Additional shortcuts:"; Components: client; Flags: unchecked

[Dirs]
; Enforce Admin/SYSTEM-only write ACLs on {app} so non-admin users cannot plant hijacked DLLs/EXEs
Name: "{app}"; Permissions: admins-full system-full users-readexec
Name: "{app}\scripts"; Permissions: admins-full system-full users-readexec
Name: "{app}\docs"; Permissions: admins-full system-full users-readexec

[Files]
; Binaries placed side-by-side in {app} so cambus-server.exe discovers DLLs directly
Source: "{#StageDir}\cambus-server.exe"; DestDir: "{app}"; Components: server; Flags: ignoreversion restartreplace
Source: "{#StageDir}\cambus_dshow_x64.dll"; DestDir: "{app}"; Components: server; Flags: ignoreversion restartreplace uninsrestartdelete
Source: "{#StageDir}\cambus_dshow_x86.dll"; DestDir: "{app}"; Components: server; Flags: ignoreversion restartreplace uninsrestartdelete
Source: "{#StageDir}\cambus-client.exe"; DestDir: "{app}"; Components: client; Flags: ignoreversion restartreplace

; Provisioning & diagnostic scripts
Source: "{#StageDir}\scripts\setup-qos-and-firewall.ps1"; DestDir: "{app}\scripts"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\scripts\uninstall-cambus.ps1"; DestDir: "{app}\scripts"; Components: core; Flags: ignoreversion

; Legal, privacy, security, and deployment documentation
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\EULA.txt"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\PRIVACY.md"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\SECURITY.md"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\README.md"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\SHA256SUMS.txt"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "{#StageDir}\docs\06_DEPLOYMENT_AND_LEGAL_GUIDE.md"; DestDir: "{app}\docs"; Components: core; Flags: ignoreversion

[Icons]
Name: "{group}\CamBus Server"; Filename: "{app}\cambus-server.exe"; Components: server; Comment: "Launch CamBus Virtual Camera Server"
Name: "{group}\CamBus Client"; Filename: "{app}\cambus-client.exe"; Components: client; Comment: "Launch CamBus Webcam Client"
Name: "{group}\CamBus Documentation\Deployment & Legal Guide"; Filename: "{app}\docs\06_DEPLOYMENT_AND_LEGAL_GUIDE.md"; Components: core
Name: "{group}\CamBus Documentation\EULA"; Filename: "{app}\EULA.txt"; Components: core
Name: "{group}\CamBus Documentation\Privacy Policy"; Filename: "{app}\PRIVACY.md"; Components: core
Name: "{group}\CamBus Documentation\Security Policy"; Filename: "{app}\SECURITY.md"; Components: core
Name: "{group}\CamBus Documentation\Third-Party Notices"; Filename: "{app}\THIRD_PARTY_NOTICES.md"; Components: core
Name: "{group}\Uninstall CamBus"; Filename: "{uninstallexe}"; Components: core
Name: "{autodesktop}\CamBus Server"; Filename: "{app}\cambus-server.exe"; Tasks: desktopicon_server; Components: server
Name: "{autodesktop}\CamBus Client"; Filename: "{app}\cambus-client.exe"; Tasks: desktopicon_client; Components: client

[Run]
; HKLM DirectShow COM registration (64-bit native + 32-bit WOW6432Node)
Filename: "{sys}\regsvr32.exe"; Parameters: "/s ""{app}\cambus_dshow_x64.dll"""; Components: server; StatusMsg: "Registering 64-bit CamBus Virtual Camera (HKLM)..."; Flags: runhidden waituntilterminated
Filename: "{syswow64}\regsvr32.exe"; Parameters: "/s ""{app}\cambus_dshow_x86.dll"""; Components: server; Check: HasSysWow64RegSvr; StatusMsg: "Registering 32-bit CamBus Virtual Camera (HKLM WOW6432Node)..."; Flags: runhidden waituntilterminated

; Scoped Windows Firewall (Private profile: UDP 47770, TCP 47771, UDP 47772) + qWave DSCP 34 / Do not use NLA = 1
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\scripts\setup-qos-and-firewall.ps1"" -ClientExe ""{app}\cambus-client.exe"" -ServerExe ""{app}\cambus-server.exe"""; Components: netcfg; StatusMsg: "Configuring Windows Firewall and qWave QoS (DSCP 34)..."; Flags: runhidden waituntilterminated

; Optional post-install launch
Filename: "{app}\cambus-server.exe"; Description: "Launch CamBus Server"; Components: server; Flags: nowait postinstall skipifsilent unchecked
Filename: "{app}\cambus-client.exe"; Description: "Launch CamBus Client"; Components: client; Flags: nowait postinstall skipifsilent unchecked

[UninstallRun]
; Unregister HKLM / HKCU DirectShow filters before files are removed
Filename: "{sys}\regsvr32.exe"; Parameters: "/u /s ""{app}\cambus_dshow_x64.dll"""; Components: server; RunOnceId: "CamBusUnregDshowX64"; Flags: runhidden waituntilterminated
Filename: "{syswow64}\regsvr32.exe"; Parameters: "/u /s ""{app}\cambus_dshow_x86.dll"""; Components: server; Check: HasSysWow64RegSvr; RunOnceId: "CamBusUnregDshowX86"; Flags: runhidden waituntilterminated

; Remove CamBus firewall rules, ActiveStore QoS policies, and NLA registry override
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\scripts\setup-qos-and-firewall.ps1"" -Uninstall"; Components: netcfg; RunOnceId: "CamBusRemoveNetCfg"; Flags: runhidden waituntilterminated

[Code]
function HasSysWow64RegSvr(): Boolean;
begin
  Result := FileExists(ExpandConstant('{syswow64}\regsvr32.exe'));
end;

function ShouldWipeUserDataOnUninstall(): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if Uppercase(ParamStr(I)) = '/WIPEUSERDATA' then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  UserDataDir: String;
  UpdatesDir: String;
  WipeData: Boolean;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    UserDataDir := ExpandConstant('{localappdata}\CamBus');
    UpdatesDir := UserDataDir + '\updates';
    if DirExists(UpdatesDir) then
    begin
      DelTree(UpdatesDir, True, True, True);
    end;
    if DirExists(UserDataDir) then
    begin
      if ShouldWipeUserDataOnUninstall() then
      begin
        WipeData := True;
      end
      else if UninstallSilent then
      begin
        WipeData := False;
      end
      else
      begin
        WipeData := MsgBox(
          'Do you also want to permanently delete your local CamBus cryptographic identity, ' +
          'paired peer trust store, consent record, and logs?' + #13#10 + #13#10 +
          'Folder: ' + UserDataDir,
          mbConfirmation,
          MB_YESNO or MB_DEFBUTTON2
        ) = IDYES;
      end;

      if WipeData then
      begin
        if not DelTree(UserDataDir, True, True, True) then
        begin
          if not UninstallSilent then
            MsgBox('Some files in ' + UserDataDir + ' could not be removed automatically.', mbInformation, MB_OK);
        end;
      end;
    end;
  end;
end;
