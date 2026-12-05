!define FOTOSHARE_FIREWALL_SCRIPT "${__FILEDIR__}\firewall.ps1"

!macro FotoshareFirewall operation failureMessage
  Push $0
  Push $1
  InitPluginsDir
  File "/oname=$PLUGINSDIR\fotoshare-firewall.ps1" "${FOTOSHARE_FIREWALL_SCRIPT}"
  ; The x86 NSIS stub can reach native PowerShell and NetSecurity through Sysnative.
  StrCpy $1 "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe"
  IfFileExists "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe" 0 +2
  StrCpy $1 "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
  nsExec::ExecToLog '"$1" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\fotoshare-firewall.ps1" -Operation ${operation} -Program "$INSTDIR\${MAINBINARYNAME}.exe"'
  Pop $0
  ${If} $0 != "0"
    DetailPrint "${failureMessage} (exit status $0)."
    IfSilent +2
    MessageBox MB_OK|MB_ICONEXCLAMATION "${failureMessage}. Check Windows Defender Firewall settings."
  ${EndIf}
  Pop $1
  Pop $0
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro FotoshareFirewall Install "Could not configure the Fotoshare inbound firewall rule"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Fotoshare Server"
    !insertmacro FotoshareFirewall Uninstall "Could not remove the Fotoshare inbound firewall rule"
  ${EndIf}
!macroend
