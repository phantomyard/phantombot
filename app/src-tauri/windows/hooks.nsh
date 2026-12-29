; Phantomyard Desktop NSIS hooks (bundle.windows.nsis.installerHooks in
; tauri.windows.conf.json).
;
; Puts <install dir>\bin first on the user's PATH so `phantomyard-ai` works in
; a new cmd or PowerShell window. That folder holds only phantomyard-ai.com, the
; console launcher (app/console), and phantombot.com, the same launcher under
; its other name (PHANTOMYARD_PHANTOMBOT_COMMAND): the uninstaller and the engine next to the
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

; A phantom that starts with Windows runs this same program from $INSTDIR in
; Windows' own session. An installer in the user's session may not close it,
; so the check for a running app fails the whole install, and so does writing
; bin\phantomyard-ai.com, a hard link to that program. A running program can be
; renamed, though: as in the engine's own update (update/binary.rs) it goes
; aside and runs on, and its next start gets the new one. Only for an install
; without questions: the wizard asks to close the app.
Var PhantomyardAsideExe
Var PhantomyardAsideCom
Var PhantomyardAsideAlias

!macro PHANTOMYARD_MOVE_ASIDE FILE ASIDE
  ${If} ${FileExists} "${FILE}"
    StrCpy ${ASIDE} "${FILE}.old"
    Delete "${ASIDE}"
    ${If} ${FileExists} "${ASIDE}"
      ; An earlier one that still runs keeps its name.
      System::Call 'kernel32::GetTickCount()i.r0'
      StrCpy ${ASIDE} "${FILE}.$0.old"
    ${EndIf}
    ClearErrors
    Rename "${FILE}" "${ASIDE}"
    ${If} ${Errors}
      StrCpy ${ASIDE} ""
    ${EndIf}
    ClearErrors
  ${EndIf}
!macroend

; The `phantombot` command: a hard link to the launcher just installed. $INSTDIR\bin
; is first on PATH, so with a separate phantombot on this PC there is no link:
; that name stays with it. A link already there is ours (the engine's migration
; makes the same one) and still is the previous launcher, so it is made again.
; A phantombot.exe elsewhere does not make it theirs: that migration leaves the old
; program at its path. A phantombot installed after the app takes the link away
; itself (install.ps1), and then this finds that phantombot and makes none.
!macro PHANTOMYARD_PHANTOMBOT_COMMAND
  ClearErrors
  ${If} ${FileExists} "$INSTDIR\bin\phantombot.com"
    !insertmacro PHANTOMYARD_MOVE_ASIDE "$INSTDIR\bin\phantombot.com" $PhantomyardAsideAlias
  ${ElseIf} ${FileExists} "$LOCALAPPDATA\Programs\phantombot\phantombot.exe"
    SetErrors
  ${Else}
    SearchPath $0 phantombot.exe
    ${If} ${Errors}
      ClearErrors
    ${Else}
      SetErrors
    ${EndIf}
  ${EndIf}
  ${IfNot} ${Errors}
    System::Call 'kernel32::CreateHardLinkW(w "$INSTDIR\bin\phantombot.com", w "$INSTDIR\bin\phantomyard-ai.com", p 0)i.r0'
    DetailPrint "phantombot command: $0"
  ${EndIf}
  ClearErrors
  Delete "$INSTDIR\bin\phantombot.com*.old"
!macroend

!macro NSIS_HOOK_PREINSTALL
  ${If} ${Silent}
  ${OrIf} $PassiveMode = 1
    !insertmacro PHANTOMYARD_MOVE_ASIDE "$INSTDIR\phantomyard-ai.exe" $PhantomyardAsideExe
    !insertmacro PHANTOMYARD_MOVE_ASIDE "$INSTDIR\bin\phantomyard-ai.com" $PhantomyardAsideCom
  ${EndIf}
!macroend

; An install that stops half way puts back what it moved, or the phantom could
; not start again.
Function .onInstFailed
  StrCmp $PhantomyardAsideExe "" com
  Delete "$INSTDIR\phantomyard-ai.exe"
  Rename "$PhantomyardAsideExe" "$INSTDIR\phantomyard-ai.exe"
  com:
  StrCmp $PhantomyardAsideCom "" done
  Delete "$INSTDIR\bin\phantomyard-ai.com"
  Rename "$PhantomyardAsideCom" "$INSTDIR\bin\phantomyard-ai.com"
  done:
FunctionEnd

!macro NSIS_HOOK_POSTINSTALL
  ; Apps up to the Rust switch shipped the TypeScript engine as a second
  ; program. An update installs over the top, so that file would stay behind.
  Delete "$INSTDIR\phantombot-host.exe"
  ; What went aside and does not run any more; a running one stays.
  Delete "$INSTDIR\phantomyard-ai.exe*.old"
  Delete "$INSTDIR\bin\phantomyard-ai.com*.old"
  !insertmacro PHANTOMYARD_PHANTOMBOT_COMMAND
  !insertmacro PHANTOMYARD_USER_PATH add
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  Delete "$INSTDIR\phantomyard-ai.exe*.old"
  Delete "$INSTDIR\bin\phantomyard-ai.com*.old"
  Delete "$INSTDIR\bin\phantombot.com"
  Delete "$INSTDIR\bin\phantombot.com*.old"
  RMDir "$INSTDIR\bin"
  RMDir "$INSTDIR"
  !insertmacro PHANTOMYARD_USER_PATH remove
!macroend
