; Per-user Windows installer for gh-rustop (SPEC §11.1, R-124).
; Built with Inno Setup 6 (`iscc /DMyAppVersion=0.2.11 packaging\windows\gh-rustop.iss`).

#ifndef MyAppVersion
  #define MyAppVersion "0.2.11"
#endif

#ifndef MyExePath
  #define MyExePath "..\..\target\release\gh-rustop.exe"
#endif

#ifndef MyOutputDir
  #define MyOutputDir "..\..\target\release"
#endif

[Setup]
AppId={{8F6E2A5C-4D9B-4B8E-9E2D-1F7A3C5B8D0E}
AppName=gh-rustop
AppVersion={#MyAppVersion}
AppPublisher=The gh-rustop contributors
DefaultDirName={localappdata}\Programs\gh-rustop
DefaultGroupName=gh-rustop
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir={#MyOutputDir}
OutputBaseFilename=gh-rustop-{#MyAppVersion}-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\gh-rustop.exe
CloseApplications=yes
RestartApplications=no
; Never replay a previously opted-in `urlscheme` task during silent updates
; after the user disabled link handling in Settings (V2-19).
UsePreviousTasks=no

[Tasks]
; Strictly opt-in (`unchecked`) so neither interactive nor silent installs
; ever silently claim `x-github-client://` over an existing handler (AGENTS.md).
Name: "urlscheme"; Description: "Register x-github-client:// links (Open in Desktop)"; Flags: unchecked; Check: ShouldOfferUrlScheme

[Files]
Source: "{#MyExePath}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\THIRD_PARTY_LICENSES"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\gh-rustop"; Filename: "{app}\gh-rustop.exe"

[Registry]
; Per-user URL scheme registration in HKCU only when explicitly opted in (SPEC §11.1).
Root: HKCU; Subkey: "Software\Classes\x-github-client"; ValueType: string; ValueName: ""; ValueData: "URL:gh-rustop"; Tasks: urlscheme
Root: HKCU; Subkey: "Software\Classes\x-github-client"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Tasks: urlscheme
Root: HKCU; Subkey: "Software\Classes\x-github-client\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\gh-rustop.exe"",0"; Tasks: urlscheme
Root: HKCU; Subkey: "Software\Classes\x-github-client\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\gh-rustop.exe"" ""%1"""; Tasks: urlscheme

[Run]
Filename: "{app}\gh-rustop.exe"; Description: "Launch gh-rustop"; Flags: nowait postinstall skipifsilent
Filename: "{app}\gh-rustop.exe"; Flags: nowait postinstall; Check: ShouldRelaunchAfterUpdate

[Code]
const
  SchemeKey = 'Software\Classes\x-github-client';
  SchemeCmdKey = 'Software\Classes\x-github-client\shell\open\command';
  HkcrCmdKey = 'x-github-client\shell\open\command';

function FirstCommandToken(const Cmd: String): String;
var
  S: String;
  EndPos: Integer;
begin
  S := Trim(Cmd);
  if S = '' then
  begin
    Result := '';
    Exit;
  end;
  if S[1] = '"' then
  begin
    Delete(S, 1, 1);
    EndPos := Pos('"', S);
    if EndPos > 0 then
      Result := Copy(S, 1, EndPos - 1)
    else
      Result := S;
  end
  else
  begin
    EndPos := Pos(' ', S);
    if EndPos > 0 then
      Result := Copy(S, 1, EndPos - 1)
    else
      Result := S;
  end;
end;

function PointsToGhRustop(const Cmd: String): Boolean;
var
  Expected: String;
  ExeToken: String;
begin
  Expected := Lowercase(ExpandConstant('{app}\gh-rustop.exe'));
  ExeToken := Lowercase(FirstCommandToken(Cmd));
  Result := (ExeToken <> '') and (ExeToken = Expected);
end;

function ShouldOfferUrlScheme: Boolean;
var
  Existing: String;
begin
  // Check the merged HKCR view (HKCU + HKLM) so a machine-wide handler is
  // never shadowed without the user noticing.
  if RegQueryStringValue(HKCR, HkcrCmdKey, '', Existing) and (Trim(Existing) <> '') then
    Result := PointsToGhRustop(Existing)
  else
    Result := True;
end;

function ShouldRelaunchAfterUpdate: Boolean;
begin
  Result := WizardSilent and (ExpandConstant('{param:RELAUNCH|0}') = '1');
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Existing: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    // Remove HKCU URL scheme registration only if its command executable
    // still matches this gh-rustop install (§11.1).
    if RegQueryStringValue(HKCU, SchemeCmdKey, '', Existing) and PointsToGhRustop(Existing) then
      RegDeleteKeyIncludingSubkeys(HKCU, SchemeKey);
  end;
end;
