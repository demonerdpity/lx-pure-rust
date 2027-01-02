; Modern Windows 11 Setup script for Sona
; Built with Inno Setup 6.7+ (WizardStyle=modern dynamic)

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif

#define AppName "Sona"
#define AppNameEn "Sona"
#define AppExeName "sona.exe"
#define AppPublisher "Sona"
#define AppURL "https://github.com/demonerdpity/lx-pure-rust"
#ifndef DistDir
#define DistDir "..\..\target\setup-stage"
#endif

[Setup]
AppId={{4D9B7E21-6C38-4F1A-9B0E-72C8D5E13A49}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}/releases
DefaultDirName={autopf}\{#AppNameEn}
DefaultGroupName={#AppName}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\dist
OutputBaseFilename=Sona-{#AppVersion}-Setup
SetupIconFile=..\..\assets\app-icon.ico
UninstallDisplayIcon={app}\{#AppExeName}
UninstallDisplayName={#AppName}
Compression=lzma2/ultra64
SolidCompression=yes
LZMAUseSeparateProcess=yes

; Modern Windows 11 Dark/Light adaptive wizard UI
WizardStyle=modern dynamic
WizardImageFile=wizard-sidebar-light.png
WizardImageFileDynamicDark=wizard-sidebar-dark.png
WizardSmallImageFile=wizard-badge.png
WizardSmallImageFileDynamicDark=wizard-badge.png
WizardImageAlphaFormat=defined

; Streamlined modern flow: Dir + Shortcuts on one clean page -> Install -> Finish
DisableWelcomePage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
DisableDirPage=no
ShowLanguageDialog=no
CloseApplications=yes
CloseApplicationsFilter=*.exe,*.dll
RestartApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"

[Messages]
chinesesimplified.SelectDirLabel3=选择 {#AppName} 的安装位置，并按需勾选快捷方式。
chinesesimplified.SelectDirBrowseLabel=点击「立即安装」开始安装，或点击「浏览」更改目标文件夹。
chinesesimplified.ButtonNext=立即安装
chinesesimplified.FinishedHeadingLabel={#AppName} 安装完成
chinesesimplified.FinishedLabelNoIcons={#AppName} {#AppVersion} 已就绪，现在即可畅听音乐。
chinesesimplified.FinishedLabel={#AppName} {#AppVersion} 已安装到你的电脑。

[InstallDelete]
Type: files; Name: "{app}\lx-pure-rust.exe"
Type: files; Name: "{autodesktop}\轻雪音乐.lnk"
Type: filesandordirs; Name: "{autoprograms}\轻雪音乐"

[Files]
Source: "{#DistDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\{#AppExeName}"; Check: CreateDesktopShortcut
Name: "{autoprograms}\{#AppName}\{#AppName}"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\{#AppExeName}"; Check: CreateStartMenuShortcut
Name: "{autoprograms}\{#AppName}\卸载 {#AppName}"; Filename: "{uninstallexe}"; Check: CreateStartMenuShortcut

[Run]
Filename: "{app}\{#AppExeName}"; Description: "立即启动 {#AppName}"; Flags: nowait postinstall skipifsilent

[Code]
var
  DesktopCheck: TNewCheckBox;
  StartMenuCheck: TNewCheckBox;

procedure InitializeWizard();
var
  BaseTop: Integer;
begin
  BaseTop := WizardForm.DirEdit.Top + WizardForm.DirEdit.Height + ScaleY(24);

  DesktopCheck := TNewCheckBox.Create(WizardForm.SelectDirPage);
  DesktopCheck.Parent := WizardForm.SelectDirPage;
  DesktopCheck.Left := WizardForm.DirEdit.Left;
  DesktopCheck.Top := BaseTop;
  DesktopCheck.Width := WizardForm.DirEdit.Width;
  DesktopCheck.Height := ScaleY(22);
  DesktopCheck.Caption := '创建桌面快捷方式';
  DesktopCheck.Checked := True;

  StartMenuCheck := TNewCheckBox.Create(WizardForm.SelectDirPage);
  StartMenuCheck.Parent := WizardForm.SelectDirPage;
  StartMenuCheck.Left := WizardForm.DirEdit.Left;
  StartMenuCheck.Top := DesktopCheck.Top + DesktopCheck.Height + ScaleY(10);
  StartMenuCheck.Width := WizardForm.DirEdit.Width;
  StartMenuCheck.Height := ScaleY(22);
  StartMenuCheck.Caption := '创建开始菜单快捷方式';
  StartMenuCheck.Checked := True;
end;

function CreateDesktopShortcut(): Boolean;
begin
  Result := DesktopCheck.Checked;
end;

function CreateStartMenuShortcut(): Boolean;
begin
  Result := StartMenuCheck.Checked;
end;
