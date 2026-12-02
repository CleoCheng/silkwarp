!macro customInit
  ; Ensure elevated/tray SilkWarp & EasyTier processes release SilkWarp.exe,
  ; app.asar, easytier-core.exe and wintun.dll before NSIS extracts updated files.
  nsExec::ExecToLog 'schtasks /End /TN SilkWarpEasyTierBoot'
  nsExec::ExecToLog 'taskkill /F /T /IM SilkWarp.exe'
  nsExec::ExecToLog 'taskkill /F /T /IM silkwarp-win-helper.exe'
  nsExec::ExecToLog 'taskkill /F /T /IM Moonlight.exe'
  nsExec::ExecToLog 'taskkill /F /T /IM easytier-core.exe'
  Sleep 500
!macroend

!macro customInstall
  CreateDirectory "$INSTDIR\resources\moonlight\Moonlight Game Streaming Project"
  nsExec::ExecToLog 'icacls "$INSTDIR\resources\moonlight\Moonlight Game Streaming Project" /grant *S-1-5-32-545:(OI)(CI)M /T /Q'
  ; Clean stale v2.0.2 legacy uninstall entry if a previous upgrade left it behind.
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\46502cb3-5dd2-59b8-88f8-cb863596a29d"
  ; Restart boot tunnel task if configured on this machine.
  nsExec::ExecToLog 'schtasks /Run /TN SilkWarpEasyTierBoot'
!macroend
