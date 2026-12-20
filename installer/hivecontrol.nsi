Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "StrFunc.nsh"
${StrStr}
${UnStrStr}

!define APP_NAME "HiveControl"
!ifndef APP_VERSION
  !define APP_VERSION "0.0.0"
!endif
!ifndef APP_FILE_VERSION
  !define APP_FILE_VERSION "0.0.0.0"
!endif
!define SERVICE_NAME "HiveControlAgent"
!define APP_EXE "hivecontrol.exe"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl"

Name "${APP_NAME} ${APP_VERSION}"
OutFile "..\dist\HiveControl-Windows-x64-Setup.exe"
InstallDir "$PROGRAMFILES64\HiveControl"
RequestExecutionLevel admin
InstallDirRegKey HKLM "Software\HiveControl" "InstallDir"

VIProductVersion "${APP_FILE_VERSION}"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "ProductVersion" "${APP_VERSION}"
VIAddVersionKey "FileDescription" "HiveControl Installer"
VIAddVersionKey "FileVersion" "${APP_VERSION}"
VIAddVersionKey "InternalName" "HiveControl-Windows-x64-Setup"
VIAddVersionKey "OriginalFilename" "HiveControl-Windows-x64-Setup.exe"
VIAddVersionKey "LegalCopyright" "HiveControl"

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
    InitPluginsDir
FunctionEnd

Function CheckCriticalCommand
    ${If} $0 != 0
        DetailPrint "$2 (exit code $0)"
        DetailPrint "$1"
        MessageBox MB_ICONSTOP|MB_OK "$2$\r$\nExit code: $0$\r$\n$1"
        Abort
    ${EndIf}
FunctionEnd

Function un.CheckCriticalCommand
    ${If} $0 != 0
        DetailPrint "$2 (exit code $0)"
        DetailPrint "$1"
        MessageBox MB_ICONSTOP|MB_OK "$2$\r$\nExit code: $0$\r$\n$1"
        Quit
    ${EndIf}
FunctionEnd

Section "HiveControl" SecMain
    SetRegView 64

    ; Stop an existing supervisor and wait for its session worker to release
    ; input before removing the service and replacing the executable.
    nsExec::ExecToStack 'sc.exe query ${SERVICE_NAME}'
    Pop $0
    Pop $1
    ${If} $0 == 0
        nsExec::ExecToStack 'net.exe stop ${SERVICE_NAME}'
        Pop $0
        Pop $1
        ${If} $0 != 0
        ${AndIf} $0 != 2
            DetailPrint "Warning: net stop returned $0: $1"
        ${EndIf}
        Sleep 1000

        StrCpy $2 0
        ${Do}
            nsExec::ExecToStack 'sc.exe delete ${SERVICE_NAME}'
            Pop $0
            Pop $1
            ${If} $0 == 0
            ${OrIf} $0 == 1060
                ${Break}
            ${EndIf}
            IntOp $2 $2 + 1
            Sleep 1000
        ${LoopUntil} $2 >= 10
        StrCpy $2 "Failed to remove the previous ${SERVICE_NAME} service"
        Call CheckCriticalCommand
        Sleep 500
    ${EndIf}

    ; Once the service and its worker are gone, any remaining process is a
    ; portable UI/worker that locks the executable. Ask the user to exit it
    ; normally so held input is released instead of force-terminating it.
    nsExec::ExecToStack 'tasklist.exe /FI "IMAGENAME eq ${APP_EXE}" /NH /FO CSV'
    Pop $0
    Pop $1
    ${StrStr} $2 $1 "${APP_EXE}"
    ${If} $2 != ""
        MessageBox MB_ICONSTOP|MB_OK "HiveControl is still running. Exit it from the tray before installing or upgrading."
        Abort
    ${EndIf}

    SetOutPath "$INSTDIR"
    File "..\dist\hivecontrol.exe"
    File "..\dist\gbild64.dll"
    File "..\dist\THIRD_PARTY_NOTICES.md"
    File /oname=$PLUGINSDIR\default-agent.json "default-agent.json"
    File /oname=$PLUGINSDIR\default-agent-status.json "default-agent-status.json"
    WriteUninstaller "$INSTDIR\uninstall.exe"

    WriteRegStr HKLM "Software\HiveControl" "InstallDir" "$INSTDIR"
    WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
    WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayVersion" "${APP_VERSION}"
    WriteRegStr HKLM "${UNINSTALL_KEY}" "Publisher" "${APP_NAME}"
    WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
    WriteRegStr HKLM "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKLM "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
    WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoModify" 1
    WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoRepair" 1

    ReadEnvStr $R0 "PROGRAMDATA"
    ${If} $R0 == ""
        StrCpy $R0 "C:\ProgramData"
    ${EndIf}
    CreateDirectory "$R0\HiveControl"
    CreateDirectory "$R0\HiveControl\logs"
    IfFileExists "$R0\HiveControl\agent.json" +2 0
        CopyFiles /SILENT "$PLUGINSDIR\default-agent.json" "$R0\HiveControl\agent.json"
    IfFileExists "$R0\HiveControl\agent-status.json" +2 0
        CopyFiles /SILENT "$PLUGINSDIR\default-agent-status.json" "$R0\HiveControl\agent-status.json"

    ; agent.json contains a machine-scope DPAPI secret. Standard users may read
    ; logs, but must not read or change the protected Agent configuration.
    nsExec::ExecToStack 'icacls "$R0\HiveControl" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX /Q'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to secure the HiveControl data directory"
    Call CheckCriticalCommand

    nsExec::ExecToStack 'icacls "$R0\HiveControl\agent.json" /inheritance:r /grant:r *S-1-5-18:F *S-1-5-32-544:F /Q'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to secure agent.json"
    Call CheckCriticalCommand

    nsExec::ExecToStack 'icacls "$R0\HiveControl\logs" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX /Q'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to secure the HiveControl log directory"
    Call CheckCriticalCommand

    ; This snapshot contains no password and is intentionally readable by
    ; standard users so the UI can show the configured Agent state.
    nsExec::ExecToStack 'icacls "$R0\HiveControl\agent-status.json" /inheritance:r /grant:r *S-1-5-18:F *S-1-5-32-544:F *S-1-5-32-545:R /Q'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to set permissions on agent-status.json"
    Call CheckCriticalCommand

    nsExec::ExecToStack 'sc.exe create ${SERVICE_NAME} binPath= "\"$INSTDIR\${APP_EXE}\" service" start= auto DisplayName= "HiveControl Agent"'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to register ${SERVICE_NAME}"
    Call CheckCriticalCommand

    nsExec::ExecToStack 'sc.exe description ${SERVICE_NAME} "HiveControl LAN remote-control Agent supervisor"'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to describe ${SERVICE_NAME}"
    Call CheckCriticalCommand

    nsExec::ExecToStack 'sc.exe failure ${SERVICE_NAME} reset= 86400 actions= restart/5000/restart/10000/restart/30000'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to configure ${SERVICE_NAME} recovery"
    Call CheckCriticalCommand

    nsExec::ExecToStack 'sc.exe start ${SERVICE_NAME}'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to start ${SERVICE_NAME}"
    Call CheckCriticalCommand

    ; Deleting an absent rule returns a non-zero code and is intentionally best-effort.
    nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="HiveControl Agent TCP"'
    Pop $0
    Pop $1
    nsExec::ExecToStack 'netsh advfirewall firewall add rule name="HiveControl Agent TCP" dir=in action=allow protocol=TCP localport=47810 profile=domain,private program="$INSTDIR\${APP_EXE}"'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to add the HiveControl TCP firewall rule"
    Call CheckCriticalCommand

    nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="HiveControl Agent UDP"'
    Pop $0
    Pop $1
    nsExec::ExecToStack 'netsh advfirewall firewall add rule name="HiveControl Agent UDP" dir=in action=allow protocol=UDP localport=47811-47812 profile=domain,private program="$INSTDIR\${APP_EXE}"'
    Pop $0
    Pop $1
    StrCpy $2 "Failed to add the HiveControl UDP firewall rule"
    Call CheckCriticalCommand

    SetShellVarContext all
    CreateDirectory "$SMPROGRAMS\HiveControl"
    CreateShortcut "$SMPROGRAMS\HiveControl\HiveControl.lnk" "$INSTDIR\${APP_EXE}" "ui"
    CreateShortcut "$DESKTOP\HiveControl.lnk" "$INSTDIR\${APP_EXE}" "ui"
SectionEnd

Section "Uninstall"
    SetRegView 64

    nsExec::ExecToStack 'sc.exe query ${SERVICE_NAME}'
    Pop $0
    Pop $1
    ${If} $0 == 0
        nsExec::ExecToStack 'net.exe stop ${SERVICE_NAME}'
        Pop $0
        Pop $1
        Sleep 1000

        StrCpy $2 0
        ${Do}
            nsExec::ExecToStack 'sc.exe delete ${SERVICE_NAME}'
            Pop $0
            Pop $1
            ${If} $0 == 0
            ${OrIf} $0 == 1060
                ${Break}
            ${EndIf}
            IntOp $2 $2 + 1
            Sleep 1000
        ${LoopUntil} $2 >= 10
        StrCpy $2 "Failed to remove ${SERVICE_NAME}; uninstall stopped"
        Call un.CheckCriticalCommand
        Sleep 500
    ${EndIf}

    nsExec::ExecToStack 'tasklist.exe /FI "IMAGENAME eq ${APP_EXE}" /NH /FO CSV'
    Pop $0
    Pop $1
    ${UnStrStr} $2 $1 "${APP_EXE}"
    ${If} $2 != ""
        MessageBox MB_ICONSTOP|MB_OK "HiveControl is still running. Exit it before uninstalling."
        Quit
    ${EndIf}

    nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="HiveControl Agent TCP"'
    Pop $0
    Pop $1
    nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="HiveControl Agent UDP"'
    Pop $0
    Pop $1

    SetShellVarContext all
    Delete "$SMPROGRAMS\HiveControl\HiveControl.lnk"
    RMDir "$SMPROGRAMS\HiveControl"
    Delete "$DESKTOP\HiveControl.lnk"
    Delete "$INSTDIR\${APP_EXE}"
    Delete "$INSTDIR\gbild64.dll"
    Delete "$INSTDIR\THIRD_PARTY_NOTICES.md"
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"

    ReadEnvStr $R0 "PROGRAMDATA"
    ${If} $R0 == ""
        StrCpy $R0 "C:\ProgramData"
    ${EndIf}
    RMDir /r "$R0\HiveControl"

    DeleteRegKey HKLM "${UNINSTALL_KEY}"
    DeleteRegKey HKLM "Software\HiveControl"
SectionEnd
