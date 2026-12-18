; Moth CLI on the per-user PATH (NSIS installer only).
;
; The NSIS bundle installs moth.exe next to the app in $INSTDIR. These hooks
; append $INSTDIR to HKCU\Environment\Path on install and remove exactly that
; entry on uninstall. The MSI bundle ships moth.exe too but has no PATH hook.
;
; Hook names: Tauri v2 (tauri-cli 2.x) inserts NSIS_HOOK_POSTINSTALL and
; NSIS_HOOK_PREUNINSTALL; customInstall / customUnInstall are provided as
; aliases so the file also works with templates that use the older names.
;
; Escaping: the PowerShell payload lives inside an NSIS double-quoted string.
; Every PowerShell $ is written as $$ (an NSIS literal dollar), while NSIS
; variables such as $SYSDIR are left unescaped so NSIS expands them. The
; payload only uses PowerShell single quotes, which are plain characters
; inside an NSIS double-quoted string.
;
; $INSTDIR is handed to PowerShell through the MOTH_INSTALL_DIR environment
; variable instead of being embedded in the command, so spaces, apostrophes
; ("C:\Users\O'Brien\...") or dollars in the install path cannot break quoting.
;
; Registry access goes through Microsoft.Win32.RegistryKey rather than the
; PowerShell registry provider or [Environment]::SetEnvironmentVariable:
; both of those *expand* REG_EXPAND_SZ values on read (turning %USERPROFILE%
; into a fixed path) and the .NET setter rewrites PATH as REG_SZ. PATH must
; stay REG_EXPAND_SZ so %VAR% entries keep expanding, and its existing entries
; must be written back exactly as they were read.
; Entries are compared case-insensitively after trimming whitespace and
; trailing backslashes, so installing twice never duplicates the entry.

; Shared PowerShell preamble ($d = this install dir, $k = HKCU\Environment,
; $p = current raw PATH value).
!define MOTH_PATH_PS_PREFIX "$$d=([Environment]::GetEnvironmentVariable('MOTH_INSTALL_DIR')).TrimEnd('\'); $$k=[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $$true); if ($$null -eq $$k) { $$k=[Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment') }; $$p=$$k.GetValue('Path', $$null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); "

; Exposes $INSTDIR to the PowerShell child process.
!macro mothPathExposeInstallDir
  System::Call 'kernel32::SetEnvironmentVariableW(t "MOTH_INSTALL_DIR", t "$INSTDIR")'
!macroend

; Appends $INSTDIR unless an equivalent entry is already present.
!macro mothPathAppend
  !insertmacro mothPathExposeInstallDir
  nsExec::ExecToLog "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe -NoProfile -NonInteractive -Command ${MOTH_PATH_PS_PREFIX}if ($$null -eq $$p) { $$p='' }; $$a=@($$p -split ';' | ForEach-Object { $$_.Trim().TrimEnd('\') } | Where-Object { $$_ -ne '' }); if (-not ($$a | Where-Object { $$_ -ieq $$d })) { $$k.SetValue('Path', ((@($$a) + $$d) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString) }"
  Pop $R9
  StrCmp $R9 "0" +2
    DetailPrint "Moth: could not add the CLI to the per-user PATH (PowerShell exit code $R9)"
!macroend

; Removes every entry equivalent to $INSTDIR, leaving the rest untouched.
!macro mothPathRemove
  !insertmacro mothPathExposeInstallDir
  nsExec::ExecToLog "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe -NoProfile -NonInteractive -Command ${MOTH_PATH_PS_PREFIX}if ($$p) { $$a=@($$p -split ';' | Where-Object { $$_.Trim() -ne '' }); $$b=@($$a | Where-Object { $$_.Trim().TrimEnd('\') -ine $$d }); if ((($$b -join ';') -ne ($$a -join ';'))) { $$k.SetValue('Path', ($$b -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString) } }"
  Pop $R9
  StrCmp $R9 "0" +2
    DetailPrint "Moth: could not remove the CLI from the per-user PATH (PowerShell exit code $R9)"
!macroend

; Tauri v2 hook names.
!macro NSIS_HOOK_POSTINSTALL
  !insertmacro mothPathAppend
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro mothPathRemove
!macroend

; Older Tauri hook names (unused by the v2 template, harmless aliases).
!macro customInstall
  !insertmacro mothPathAppend
!macroend

!macro customUnInstall
  !insertmacro mothPathRemove
!macroend
