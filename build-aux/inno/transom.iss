; Transom — Inno Setup installer script (scripts/build-windows.ps1 -InnoSetup)
;
; Installs the bundled dist tree as-is, keeping MSYS2's prefix shape: bin\transom.exe
; beside the GTK, libadwaita, FreeRDP and FFmpeg DLLs, share\ and lib\ beside bin\,
; so GLib and GTK find their data from their own DLL location (no environment).
; Registers the rdp: URL scheme and .rdp files (Microsoft's connection files).
; Installing for all users, locks down FreeRDP's machine-wide configuration folder
; ([Code], LockFolder), and the install folder if it isn't in Program Files ([Code],
; LockInstallFolder). Lets AppContainers read the install folder and that configuration
; folder, as Program Files does: the engine's helper process, bin\transom-engine.exe,
; runs in one (docs/decisions/0010-engine-helper-windows.md).
;
; Preprocessor defines (iscc /D…):
;   AppVersion        Cargo package version, e.g. "0.1.0"
;   AppNumericVersion four-part numeric form, e.g. "0.1.0.0"
;   SourceDir         the bundled dist folder (dist\transom-windows)
;   OutputDir         where to write the installer
;   TargetArch        "x64" or "arm64"

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef AppNumericVersion
  #define AppNumericVersion "0.1.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\dist\transom-windows"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif
#ifndef TargetArch
  #define TargetArch "x64"
#endif

[Setup]
AppName=Transom
AppVersion={#AppVersion}
AppVerName=Transom
; UUID v5 of the URL namespace and https://github.com/jm2/transom/io.github.jm2.Transom.
; Must never change.
AppId={{00EBE9DA-1A8A-5C74-8319-E605492192F5}
VersionInfoVersion={#AppNumericVersion}
VersionInfoProductVersion={#AppNumericVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoProductTextVersion={#AppVersion}
VersionInfoProductName=Transom
VersionInfoDescription=Transom Setup
VersionInfoCopyright=Copyright (C) 2026 Transom contributors
AppPublisher=Transom contributors
AppPublisherURL=https://github.com/jm2/transom
AppSupportURL=https://github.com/jm2/transom/issues
AppUpdatesURL=https://github.com/jm2/transom/releases
DefaultDirName={autopf}\Transom
DefaultGroupName=Transom
UninstallDisplayIcon={app}\bin\transom.exe
OutputDir={#OutputDir}
OutputBaseFilename=transom-setup
Compression=lzma2/ultra64
SolidCompression=yes
SetupIconFile=..\..\data\transom.ico
LicenseFile=..\..\COPYING
WizardStyle=modern
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=commandline dialog
DisableDirPage=auto
DisableProgramGroupPage=auto
CloseApplications=yes
CloseApplicationsFilter=transom.exe,transom-engine.exe
ChangesAssociations=yes
SetupLogging=yes
#if TargetArch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#elif TargetArch == "x64"
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#else
  #error Unsupported TargetArch; expected x64 or arm64
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "rdpfiles"; Description: "Open .rdp files and rdp:// links with Transom"; GroupDescription: "File associations:"; Flags: unchecked

[InstallDelete]
; Upgrades replace the app-owned tree wholesale (no stale DLLs, loaders or licence
; files of packages a newer build no longer bundles). Only over an earlier Transom
; install: never in an existing folder picked for a fresh one.
Type: filesandordirs; Name: "{app}\bin"; Check: IsTransomUpgrade
Type: filesandordirs; Name: "{app}\lib"; Check: IsTransomUpgrade
Type: filesandordirs; Name: "{app}\share"; Check: IsTransomUpgrade
Type: filesandordirs; Name: "{app}\licenses"; Check: IsTransomUpgrade

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Registry]
; .rdp files (Remote Desktop Connection files) and rdp:// links, only with the (opt-in)
; rdpfiles task. HKA = HKLM for an admin install, HKCU for a per-user one. Existing
; .rdp handlers (mstsc) keep their ProgID; Transom is added to "Open with". The rdp
; key is shared with other clients, so the uninstaller removes it only while it still
; opens Transom ([Code], CurUninstallStepChanged), not with uninsdeletekey.
Root: HKA; Subkey: "Software\Classes\Transom.rdp"; ValueType: string; ValueData: "Remote Desktop Connection"; Flags: uninsdeletekey; Tasks: rdpfiles
Root: HKA; Subkey: "Software\Classes\Transom.rdp\DefaultIcon"; ValueType: string; ValueData: "{app}\bin\transom.exe,0"; Tasks: rdpfiles
Root: HKA; Subkey: "Software\Classes\Transom.rdp\shell\open\command"; ValueType: string; ValueData: """{app}\bin\transom.exe"" -- ""%1"""; Tasks: rdpfiles
Root: HKA; Subkey: "Software\Classes\.rdp\OpenWithProgids"; ValueType: string; ValueName: "Transom.rdp"; ValueData: ""; Flags: uninsdeletevalue; Tasks: rdpfiles
Root: HKA; Subkey: "Software\Classes\rdp"; ValueType: string; ValueData: "URL:Remote Desktop Protocol"; Tasks: rdpfiles
Root: HKA; Subkey: "Software\Classes\rdp"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Tasks: rdpfiles
Root: HKA; Subkey: "Software\Classes\rdp\DefaultIcon"; ValueType: string; ValueData: "{app}\bin\transom.exe,0"; Tasks: rdpfiles
Root: HKA; Subkey: "Software\Classes\rdp\shell\open\command"; ValueType: string; ValueData: """{app}\bin\transom.exe"" -- ""%1"""; Tasks: rdpfiles

[Icons]
Name: "{group}\Transom"; Filename: "{app}\bin\transom.exe"
Name: "{group}\Uninstall Transom"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Transom"; Filename: "{app}\bin\transom.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\bin\transom.exe"; Description: "Launch Transom"; Flags: nowait postinstall skipifsilent

[Code]
var
  UpgradeKnown, Upgrade: Boolean;

function GetFileAttributesW(lpFileName: String): Cardinal;
  external 'GetFileAttributesW@kernel32.dll stdcall';
// Handles are Integers, as in Inno Setup's own examples; -1 is INVALID_HANDLE_VALUE.
function CreateFileW(lpFileName: String; dwDesiredAccess, dwShareMode: Cardinal;
  lpSecurityAttributes: Integer; dwCreationDisposition, dwFlagsAndAttributes: Cardinal;
  hTemplateFile: Integer): Integer;
  external 'CreateFileW@kernel32.dll stdcall';
function GetFinalPathNameByHandleW(hFile: Integer; lpszFilePath: String;
  cchFilePath, dwFlags: Cardinal): Cardinal;
  external 'GetFinalPathNameByHandleW@kernel32.dll stdcall';
function CloseHandle(hObject: Integer): Integer;
  external 'CloseHandle@kernel32.dll stdcall';

// [InstallDelete]: an earlier Transom install in this folder. Inno evaluates each
// entry's Check just before that entry, and the first entry deletes bin\transom.exe,
// so decide once, on the first call (before anything is deleted), and keep the answer.
function IsTransomUpgrade: Boolean;
begin
  if not UpgradeKnown then
  begin
    Upgrade := FileExists(ExpandConstant('{app}\bin\transom.exe'));
    UpgradeKnown := True;
  end;
  Result := Upgrade;
end;

// Delete Software\Classes\rdp (HKA) only if its open command is still Transom's: another
// client may have registered the rdp: scheme since.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RootKey: Integer;  // HKLM or HKCU (Pascal Script root keys are Integer constants)
  Command, Exe: String;
begin
  if CurUninstallStep <> usUninstall then
    Exit;
  if IsAdminInstallMode then
    RootKey := HKLM
  else
    RootKey := HKCU;
  Exe := '"' + ExpandConstant('{app}\bin\transom.exe') + '"';
  if RegQueryStringValue(RootKey, 'Software\Classes\rdp\shell\open\command', '', Command) and
     (Pos(Lowercase(Exe), Lowercase(Command)) = 1) then
    RegDeleteKeyIncludingSubkeys(RootKey, 'Software\Classes\rdp');
end;

// FreeRDP's machine-wide configuration (docs/security.md): Transom points FreeRDP at
// {commonappdata}\Transom\FreeRDP and its WinPR subfolder, and refuses to connect while
// another account could have changed them. Every account can create folders in
// ProgramData, and a folder an administrator makes there inherits permissions that
// let every account add files to it. So, installing for all users, make each of the
// three folders belong to Administrators, inheriting nothing, with full control for
// Administrators and SYSTEM and read access for Users and for ALL APPLICATION PACKAGES
// (the engine's helper reads them from its AppContainer). One that already exists
// (another account may have made it first) gets the same owner and permissions; what
// is in it keeps its own, so Transom still refuses a file another account put there.
// A link in a folder's place is removed first, and icacls runs with /L: the
// permissions never go to what a link points to.
//
// The uninstaller leaves the folders: an empty locked folder does no harm, and
// removing it would let another account make it again, for a Transom installed per
// user or run from the zip (which can't lock it; Transom's own check covers them).
function Icacls(const Dir, Params: String): Boolean;
var
  Code: Integer;
begin
  Result := Exec(ExpandConstant('{sys}\icacls.exe'), '"' + Dir + '" ' + Params + ' /L /Q', '',
    SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
  if not Result then
    Log(Format('icacls "%s" %s failed (%d)', [Dir, Params, Code]));
end;

// Dir (a folder) belongs to Administrators, inherits nothing, and gives full control
// to Administrators and SYSTEM and read access to Users and to every AppContainer (ALL
// APPLICATION PACKAGES, S-1-15-2-1, as Program Files does: the engine's helper runs in
// one); what is in it inherits that, unless it has permissions of its own.
function LockPermissions(const Dir: String): Boolean;
begin
  // Owner first, so that a previous owner loses its implicit right to change the
  // permissions; /reset drops entries added to the folder itself.
  Result := Icacls(Dir, '/setowner *S-1-5-32-544') and Icacls(Dir, '/reset') and
    Icacls(Dir, '/inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F ' +
      '*S-1-5-32-545:(OI)(CI)RX *S-1-15-2-1:(OI)(CI)RX');
  if Result then
    Log('Locked ' + Dir);
end;

function LockFolder(const Dir: String): Boolean;
var
  Attrs: Cardinal;
begin
  Result := False;
  Attrs := GetFileAttributesW(Dir);
  if Attrs <> $FFFFFFFF then  // INVALID_FILE_ATTRIBUTES: nothing there
  begin
    if (Attrs and FILE_ATTRIBUTE_REPARSE_POINT) <> 0 then
    begin
      // RemoveDir removes a junction or folder link itself, DeleteFile a file link.
      if not RemoveDir(Dir) and not DeleteFile(Dir) then
      begin
        Log('Could not remove the link ' + Dir);
        Exit;
      end;
    end
    else if ((Attrs and FILE_ATTRIBUTE_DIRECTORY) = 0) and not DeleteFile(Dir) then
    begin
      Log('Could not remove the file ' + Dir);
      Exit;
    end;
  end;
  if not DirExists(Dir) and not CreateDir(Dir) then
  begin
    Log('Could not create ' + Dir);
    Exit;
  end;
  Result := LockPermissions(Dir);
end;

// The install folder, installing for all users anywhere but Program Files
// (docs/security.md). A folder an administrator makes elsewhere, such as C:\Transom,
// inherits permissions that let every account change what is in it, and transom.exe
// loads the DLLs and modules installed there: another account could run its code as
// whoever starts Transom. So lock {app} as LockFolder locks the configuration folders,
// before any file is installed: every file in it inherits that, and so do the files of
// an earlier install there, unless they have permissions of their own. A link in the
// folder's place, or in a folder above it, isn't removed (it may be where the
// administrator chose to install): setup stops instead, as it does when the folder
// can't be locked (on a drive without permissions, such as FAT). icacls's /L keeps the
// permissions off a link in the folder's own place, but follows one above it: for
// C:\Staging\alias\Private, where alias is a junction to C:\Protected, it would lock
// C:\Protected\Private, giving every account read access to it. So setup also holds
// {app} open while icacls runs, and checks that the handle is on the folder it asked
// for (LockInstallFolder). An account that can rename a folder above {app} could still
// put its own files at that path later: installing for all users, choose Program Files
// or a folder only administrators can change. Installs for the current user only (by
// default in their AppData\Local\Programs) are left as they are.
function InProgramFiles(const Dir: String): Boolean;
var
  Path: String;
begin
  Path := Lowercase(AddBackslash(ExpandFileName(Dir)));
  Result := (Pos(Lowercase(AddBackslash(ExpandConstant('{commonpf32}'))), Path) = 1) or
    (IsWin64 and (Pos(Lowercase(AddBackslash(ExpandConstant('{commonpf64}'))), Path) = 1));
end;

// Whether Path, or a folder above it that exists, is a link (a junction, a symbolic
// link or a mount point: any reparse point).
function LinkOnPath(const Path: String): Boolean;
var
  Dir, Parent: String;
  Attrs: Cardinal;
begin
  Result := False;
  Dir := Path;
  while True do
  begin
    Attrs := GetFileAttributesW(Dir);
    if (Attrs <> $FFFFFFFF) and ((Attrs and FILE_ATTRIBUTE_REPARSE_POINT) <> 0) then
    begin
      Log(Dir + ' is a link');
      Result := True;
      Exit;
    end;
    // The root is its own parent; every other step is shorter.
    Parent := ExtractFileDir(Dir);
    if Parent = Dir then
      Exit;
    Dir := Parent;
  end;
end;

// The path a handle is open on, as Windows resolves it (links followed), without the
// \\?\ prefix; '' if it can't be read.
function FinalPath(Handle: Integer): String;
var
  Len: Cardinal;
begin
  SetLength(Result, 1024);
  // 0: FILE_NAME_NORMALIZED, VOLUME_NAME_DOS (C:\...).
  Len := GetFinalPathNameByHandleW(Handle, Result, 1024, 0);
  if (Len = 0) or (Len >= 1024) then
  begin
    Result := '';
    Exit;
  end;
  SetLength(Result, Len);
  if Pos('\\?\UNC\', Result) = 1 then
    Result := '\\' + Copy(Result, 9, Length(Result))
  else if Pos('\\?\', Result) = 1 then
    Result := Copy(Result, 5, Length(Result));
end;

// Lock App (an absolute path without a trailing backslash) as described above.
function LockInstallFolder(const App: String): Boolean;
var
  Pin: Integer;
  Resolved: String;
begin
  Result := False;
  // Before creating anything: ForceDirectories would make folders where a link leads.
  if LinkOnPath(App) then
    Exit;
  if not ForceDirectories(App) then
  begin
    Log('Could not create ' + App);
    Exit;
  end;
  // App itself, not what a link in its place leads to: FILE_LIST_DIRECTORY (an access
  // that sharing applies to; FILE_READ_ATTRIBUTES alone doesn't), shared for reading
  // and writing but not deleting, so it can't be renamed or removed while this is
  // open, and nor can the folders above it, which Windows doesn't rename or remove
  // while something in them is open. OPEN_EXISTING; FILE_FLAG_BACKUP_SEMANTICS (to
  // open a folder) and FILE_FLAG_OPEN_REPARSE_POINT.
  Pin := CreateFileW(App, $0001, $0003, 0, 3, $02000000 or $00200000, 0);
  if Pin = -1 then
  begin
    Log('Could not open ' + App + ': ' + SysErrorMessage(DLLGetLastError));
    Exit;
  end;
  try
    // A link swapped in above App since LinkOnPath looked would show here.
    Resolved := FinalPath(Pin);
    if CompareText(Resolved, App) <> 0 then
      Log(App + ' is ' + Resolved + ' (a folder above it is a link)')
    else
      Result := LockPermissions(App);
  finally
    CloseHandle(Pin);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  App: String;
begin
  Result := '';
  App := RemoveBackslashUnlessRoot(ExpandFileName(ExpandConstant('{app}')));
  if not IsAdminInstallMode or InProgramFiles(App) or LockInstallFolder(App) then
    Exit;
  Result := 'Setup couldn''t make ' + App + ' changeable only by administrators (the ' +
    'setup log says why), so other accounts could change the programs in it. Install ' +
    'Transom in Program Files, or in a folder on an NTFS drive with no link in its path.';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Base, Folder: String;
  I: Integer;
begin
  if CurStep <> ssPostInstall then
    Exit;
  // Installed for one user (in their profile, which AppContainers can't read): let
  // every AppContainer read and run Transom's files, as Program Files does, so that the
  // engine's helper (bin\transom-engine.exe) can start in one. Nothing in them is
  // secret. Transom's own folders only, not the install folder: it may be one that
  // holds other files, which would inherit the grant (an AppContainer needs no access
  // to the folders above the ones it reads).
  if not IsAdminInstallMode then
  begin
    for I := 0 to 2 do
    begin
      case I of
        0: Folder := ExpandConstant('{app}\bin');
        1: Folder := ExpandConstant('{app}\lib');
      else
        Folder := ExpandConstant('{app}\share');
      end;
      if not Icacls(Folder, '/grant *S-1-15-2-1:(OI)(CI)RX') then
        Log('The engine helper (TRANSOM_ENGINE=helper) won''t start: AppContainers can''t ' +
          'read ' + Folder);
    end;
    Exit;
  end;
  Base := ExpandConstant('{commonappdata}\Transom');
  if not (LockFolder(Base) and LockFolder(Base + '\FreeRDP') and
          LockFolder(Base + '\FreeRDP\WinPR')) then
    SuppressibleMsgBox('Setup couldn''t make ' + Base + ' changeable only by administrators ' +
      '(the setup log says why). Until it is, Transom refuses to connect if another ' +
      'account has changed FreeRDP''s settings there.', mbError, MB_OK, IDOK);
end;
