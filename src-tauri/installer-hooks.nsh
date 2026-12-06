!macro NSIS_HOOK_PREINSTALL
  DetailPrint "Closing existing Dynamic Notch instances..."
  nsExec::Exec 'taskkill /F /IM dynamic-notch.exe'
!macroend

!macro NSIS_HOOK_POSTINSTALL
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  DetailPrint "Closing existing Dynamic Notch instances..."
  nsExec::Exec 'taskkill /F /IM dynamic-notch.exe'
!macroend
