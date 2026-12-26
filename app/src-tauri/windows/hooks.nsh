; Phantomyard Desktop NSIS hooks (bundle.windows.nsis.installerHooks in
; tauri.windows.conf.json).
;
; Puts <install dir>\bin first on the user's PATH so `phantomyard-ai` works in
; a new cmd or PowerShell window and shadows any legacy phantombot entry. That folder holds only phantomyard-ai.com, the
; console launcher (app/console): the uninstaller and the engine next to the
; app stay off PATH.
;
; The edit runs in PowerShell on the raw registry value: NSIS strings stop at
; 1024 characters, which would truncate a long PATH, and %VAR% entries must
; stay unexpanded (REG_EXPAND_SZ). The folder reaches PowerShell through an
; environment variable, so a quote in the user's profile path cannot break the
; command. Both edits are idempotent and never fail the install: an update
; that reinstalls over the top leaves exactly one entry.

!macro PHANTOMYARD_USER_PATH OP
  System::Call 'Kernel32::SetEnvironmentVariable(t "PHANTOMYARD_BIN", t "$INSTDIR\bin")i'
  System::Call 'Kernel32::SetEnvironmentVariable(t "PHANTOMYARD_PATH_OP", t "${OP}")i'
  nsExec::ExecToLog `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$d = $$env:PHANTOMYARD_BIN.TrimEnd('\'); $$k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment'); $$v = [string]$$k.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); $$p = @($$v -split ';' | Where-Object { $$_ -and ($$_.TrimEnd('\') -ine $$d) }); if ($$env:PHANTOMYARD_PATH_OP -eq 'add') { $$p = @($$d) + $$p }; if ($$p.Count) { $$k.SetValue('Path', ($$p -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString) } elseif ($$v) { $$k.DeleteValue('Path', $$false) }"`
  Pop $0
  DetailPrint "user PATH ${OP} $INSTDIR\bin: $0"
  ; Tell open Explorer windows (and the shells they start) PATH changed.
  SendMessage 0xFFFF 0x001A 0 "STR:Environment" /TIMEOUT=5000
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Apps up to the Rust switch shipped the TypeScript engine as a second
  ; program. An update installs over the top, so that file would stay behind.
  Delete "$INSTDIR\phantombot-host.exe"
  !insertmacro PHANTOMYARD_USER_PATH add
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  !insertmacro PHANTOMYARD_USER_PATH remove
!macroend
