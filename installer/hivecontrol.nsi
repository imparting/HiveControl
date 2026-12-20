Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!define APP_NAME "HiveControl"
!define APP_VERSION "0.1.0"
!define SERVICE_NAME "HiveControlAgent"
!define APP_EXE "hivecontrol.exe"

Name "${APP_NAME} ${APP_VERSION}"
OutFile "..\dist\HiveControl-Windows-x64-Setup.exe"
InstallDir "$PROGRAMFILES64\HiveControl"
RequestExecutionLevel admin
InstallDirRegKey HKLM "Software\HiveControl" "InstallDir"

!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Function .onInit
    ${IfNot} ${RunningX64}
        MessageBox MB_OK|MB_ICONSTOP "HiveControl requires 64-bit Windows 10 or Windows 11."
        Abort
    ${EndIf}
FunctionEnd
Section "HiveControl" SecMain
    SetRegView 64
    SetOutPath "$INSTDIR"

    ; Stop the supervisor and its session worker before replacing a running EXE.
    ExecWait 'sc.exe stop ${SERVICE_NAME}'
    Sleep 2000
    ExecWait 'sc.exe delete ${SERVICE_NAME}'
    Sleep 500

    File "..\target\release\hivecontrol.exe"
    File "..\third_party\km04\gbild64.dll"
    File "..\THIRD_PARTY_NOTICES.md"
    WriteUninstaller "$INSTDIR\uninstall.exe"

    WriteRegStr HKLM "Software\HiveControl" "InstallDir" "$INSTDIR"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl" "DisplayName" "HiveControl"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl" "DisplayVersion" "${APP_VERSION}"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl" "InstallLocation" "$INSTDIR"

    ReadEnvStr $0 "PROGRAMDATA"
    CreateDirectory "$0\HiveControl"
    CreateDirectory "$0\HiveControl\logs"
    IfFileExists "$0\HiveControl\agent.json" +2 0
        CopyFiles /SILENT "default-agent.json" "$0\HiveControl\agent.json"

    ; Keep the plaintext Agent password out of reach of standard users: agent.json is restricted to SYSTEM and Administrators (no Users RX). The UI
    ; is expected to request elevation before changing the Agent configuration.
    nsExec::ExecToLog 'icacls "$0\HiveControl" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX /Q'
    nsExec::ExecToLog 'icacls "$0\HiveControl\agent.json" /inheritance:r /grant:r *S-1-5-18:F *S-1-5-32-544:F /Q'
    nsExec::ExecToLog 'icacls "$0\HiveControl\logs" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX /Q'

    nsExec::ExecToLog 'sc.exe create ${SERVICE_NAME} binPath= "\"$INSTDIR\${APP_EXE}\" service" start= auto DisplayName= "HiveControl Agent"'
    nsExec::ExecToLog 'sc.exe description ${SERVICE_NAME} "HiveControl LAN remote-control Agent supervisor"'
    nsExec::ExecToLog 'sc.exe failure ${SERVICE_NAME} reset= 86400 actions= restart/5000/restart/10000/restart/30000'
    nsExec::ExecToLog 'sc.exe start ${SERVICE_NAME}'

    nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="HiveControl Agent TCP"'
    nsExec::ExecToLog 'netsh advfirewall firewall add rule name="HiveControl Agent TCP" dir=in action=allow protocol=TCP localport=47810 profile=domain,private program="$INSTDIR\${APP_EXE}"'
    nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="HiveControl Agent UDP"'
    nsExec::ExecToLog 'netsh advfirewall firewall add rule name="HiveControl Agent UDP" dir=in action=allow protocol=UDP localport=47811-47812 profile=domain,private program="$INSTDIR\${APP_EXE}"'

    SetShellVarContext all
    CreateDirectory "$SMPROGRAMS\HiveControl"
    CreateShortcut "$SMPROGRAMS\HiveControl\HiveControl.lnk" "$INSTDIR\${APP_EXE}" "ui"
    CreateShortcut "$DESKTOP\HiveControl.lnk" "$INSTDIR\${APP_EXE}" "ui"
SectionEnd

Section "Uninstall"
    SetRegView 64
    ExecWait 'sc.exe stop ${SERVICE_NAME}'
    Sleep 2000
    ExecWait 'sc.exe delete ${SERVICE_NAME}'
    Sleep 500
    ExecWait 'netsh advfirewall firewall delete rule name="HiveControl Agent TCP"'
    ExecWait 'netsh advfirewall firewall delete rule name="HiveControl Agent UDP"'
    SetShellVarContext all
    Delete "$SMPROGRAMS\HiveControl\HiveControl.lnk"
    RMDir "$SMPROGRAMS\HiveControl"
    Delete "$DESKTOP\HiveControl.lnk"
    Delete "$INSTDIR\${APP_EXE}"
    Delete "$INSTDIR\gbild64.dll"
    Delete "$INSTDIR\THIRD_PARTY_NOTICES.md"
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"
    DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl"
    DeleteRegKey HKLM "Software\HiveControl"
SectionEnd