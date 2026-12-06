Unicode True
SetCompressor /SOLID lzma

!ifndef APP_VERSION
  !define APP_VERSION "3.0.0"
!endif

!include "MUI2.nsh"
!include "FileFunc.nsh"

!insertmacro GetParameters
!insertmacro GetOptions

Name "Glyph"
OutFile "..\dist\Glyph-Setup-${APP_VERSION}.exe"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\Glyph"
InstallDirRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "InstallLocation"

ShowInstDetails nevershow
ShowUnInstDetails nevershow

Var /GLOBAL CmdParams
Var /GLOBAL IsUpdated
Var /GLOBAL ForceRun

!define MUI_ABORTWARNING
!define MUI_ICON "..\assets\logo.ico"
!define MUI_UNICON "..\assets\logo.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\Glyph.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch Glyph"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

; ---------------------------------------------------------------------------
; Running-program helpers, shared by the installer and the uninstaller.
;
; Nothing here looks processes up by image name. A program counts as "running"
; only if its file inside $INSTDIR is in use, and only the process started
; from exactly that file is ever asked to close or ended. A glyph-cli.exe
; running from some other folder is never touched.
; ---------------------------------------------------------------------------
!macro GlyphProcessHelpers UN

; In:  full path on the stack.
; Out: "1" if the file exists and cannot be opened for writing (Windows refuses
;      that while the file is a running program), otherwise "0".
; A read-only attribute would also make the open fail and the file look like a
; running program, so it is cleared first. The file is one of Glyph's own and
; is about to be replaced or deleted anyway.
Function ${UN}IsLocked
  Exch $R0
  Push $R1
  IfFileExists "$R0" 0 not_locked
  SetFileAttributes "$R0" NORMAL
  ClearErrors
  FileOpen $R1 "$R0" a
  IfErrors locked
  FileClose $R1
  not_locked:
    StrCpy $R0 "0"
    Goto done
  locked:
    StrCpy $R0 "1"
  done:
  Pop $R1
  Exch $R0
FunctionEnd

; In:  full path, then number of 250 ms attempts.
; Out: "0" once the file is free, "1" if it is still locked after the last attempt.
Function ${UN}WaitUnlocked
  Exch $R1
  Exch
  Exch $R0
  Push $R2
  wait_loop:
    Push "$R0"
    Call ${UN}IsLocked
    Pop $R2
    StrCmp $R2 "0" wait_done
    IntOp $R1 $R1 - 1
    IntCmp $R1 0 wait_done wait_done
    Sleep 250
    Goto wait_loop
  wait_done:
  StrCpy $R0 $R2
  Pop $R2
  Exch $R0
  Exch
  Pop $R1
FunctionEnd

; In:  full path of an .exe, then "close" (ask its window to close, as clicking
;      X would) or "kill" (end it).
; Acts only on processes whose executable is exactly that path. The path is
; handed to PowerShell in an environment variable so it is never parsed as
; script. If PowerShell is blocked this does nothing and the callers cope.
Function ${UN}SignalProgram
  Exch $R1
  Exch
  Exch $R0
  Push $R2
  System::Call 'kernel32::SetEnvironmentVariable(t "GLYPH_SETUP_TARGET", t "$R0")'
  StrCmp $R1 "kill" 0 signal_close
    StrCpy $R2 "Stop-Process -Id $$_.ProcessId -Force"
    Goto signal_send
  signal_close:
    StrCpy $R2 "[void](Get-Process -Id $$_.ProcessId).CloseMainWindow()"
  signal_send:
  nsExec::Exec '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "Get-CimInstance Win32_Process | Where-Object { $$_.ExecutablePath -eq $$env:GLYPH_SETUP_TARGET } | ForEach-Object { $R2 }"'
  Pop $R2 ; exit code, unused: what counts is whether the file is released afterwards
  Pop $R2
  Pop $R0
  Pop $R1
FunctionEnd

; In:  full path of an .exe.
; Out: "0" if it is not running (any more), "1" if it could not be stopped.
; Ends the program started from that path, if there is one, and waits up to
; 5 seconds for Windows to release the file.
Function ${UN}EndProgram
  Exch $R0
  Push $R1
  Push "$R0"
  Call ${UN}IsLocked
  Pop $R1
  StrCmp $R1 "0" end_done
  Push "$R0"
  Push "kill"
  Call ${UN}SignalProgram
  Push "$R0"
  Push 20
  Call ${UN}WaitUnlocked
  Pop $R1
  end_done:
  StrCpy $R0 $R1
  Pop $R1
  Exch $R0
FunctionEnd

!macroend

!insertmacro GlyphProcessHelpers ""
!insertmacro GlyphProcessHelpers "un."

Function .onInit
  StrCpy $IsUpdated "0"
  StrCpy $ForceRun "0"
  ${GetParameters} $CmdParams

  ClearErrors
  ${GetOptions} $CmdParams "--updated" $R0
  IfErrors not_updated 0
    StrCpy $IsUpdated "1"
    SetSilent silent
  not_updated:

  ClearErrors
  ${GetOptions} $CmdParams "--force-run" $R0
  IfErrors not_forcerun 0
    StrCpy $ForceRun "1"
  not_forcerun:
FunctionEnd

; Makes sure the Glyph window that runs from $INSTDIR is closed before its
; file is replaced. Who decides depends on how setup was started:
;   - in-app update (--updated): the app asked for this and is already quitting.
;     Wait for it; end it only if it has not gone after 15 seconds.
;   - any other silent run (/S): nobody can be asked, so nothing is closed. The
;     running copy is set aside by the caller and keeps working until it exits.
;   - interactive: ask first. Cancel leaves everything untouched.
Function CloseRunningGui
  Push $R0

  StrCmp $IsUpdated "1" 0 not_self_update
    Push "$INSTDIR\Glyph.exe"
    Push 60
    Call WaitUnlocked
    Pop $R0
    StrCmp $R0 "0" gui_done
    Push "$INSTDIR\Glyph.exe"
    Call EndProgram
    Pop $R0
    Goto gui_done
  not_self_update:

  IfSilent gui_done

  gui_check:
    Push "$INSTDIR\Glyph.exe"
    Call IsLocked
    Pop $R0
    StrCmp $R0 "0" gui_done
    MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "Glyph is running from this folder.$\r$\n$\r$\nSetup has to close the Glyph window to replace it. Terminals, tunnels and file transfers open in that window will be disconnected. Sessions running in glyph-cli are not affected.$\r$\n$\r$\nClick OK to close Glyph and continue, or Cancel to stop setup and leave everything as it is." /SD IDCANCEL IDOK gui_close
    Abort "Setup was cancelled because Glyph is still running."
  gui_close:
    Push "$INSTDIR\Glyph.exe"
    Push "close"
    Call SignalProgram
    Push "$INSTDIR\Glyph.exe"
    Push 20
    Call WaitUnlocked
    Pop $R0
    StrCmp $R0 "0" gui_done
    ; Closing the window only hides Glyph to the tray, or it did not react.
    Push "$INSTDIR\Glyph.exe"
    Call EndProgram
    Pop $R0
    StrCmp $R0 "0" gui_done
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Glyph could not be closed automatically.$\r$\n$\r$\nPlease quit it yourself (right-click its tray icon and choose Quit), then click Retry. Cancel stops setup." /SD IDCANCEL IDRETRY gui_check
    Abort "Setup was cancelled because Glyph is still running."

  gui_done:
  Pop $R0
FunctionEnd

; In: full path. If the file is in use, renames it to "<name>.old.<ticks>" so a
; new copy can be written while the running program keeps its own file. Stale
; copies from earlier runs are removed first (those still in use stay).
Function SetAsideIfLocked
  Exch $R0
  Push $R1
  Delete "$R0.old*"
  Push "$R0"
  Call IsLocked
  Pop $R1
  StrCmp $R1 "0" aside_done
  System::Call 'kernel32::GetTickCount()i.R1'
  ClearErrors
  Rename "$R0" "$R0.old.$R1"
  aside_done:
  Pop $R1
  Pop $R0
FunctionEnd

; Removes the runtime files of the Electron-based Glyph v2 when upgrading over
; it. $INSTDIR is chosen by the user, so this runs only if the folder really
; holds that version (its application archive next to its Glyph.exe), and it
; deletes files by exact name: no wildcards over the folder itself (only over
; Electron's own locales\ folder), no recursive delete of a folder Electron did
; not create.
Function RemoveLegacyElectronFiles
  IfFileExists "$INSTDIR\resources\app.asar" 0 legacy_done
  IfFileExists "$INSTDIR\Glyph.exe" 0 legacy_done

  Delete "$INSTDIR\chrome_100_percent.pak"
  Delete "$INSTDIR\chrome_200_percent.pak"
  Delete "$INSTDIR\resources.pak"
  Delete "$INSTDIR\icudtl.dat"
  Delete "$INSTDIR\snapshot_blob.bin"
  Delete "$INSTDIR\v8_context_snapshot.bin"
  Delete "$INSTDIR\natives_blob.bin"
  Delete "$INSTDIR\d3dcompiler_47.dll"
  Delete "$INSTDIR\dxcompiler.dll"
  Delete "$INSTDIR\dxil.dll"
  Delete "$INSTDIR\ffmpeg.dll"
  Delete "$INSTDIR\libEGL.dll"
  Delete "$INSTDIR\libGLESv2.dll"
  Delete "$INSTDIR\vk_swiftshader.dll"
  Delete "$INSTDIR\vulkan-1.dll"
  Delete "$INSTDIR\vk_swiftshader_icd.json"
  Delete "$INSTDIR\LICENSE.electron.txt"
  Delete "$INSTDIR\LICENSES.chromium.html"

  ; Chromium's locale packs. RMDir without /r removes the folder only if empty.
  Delete "$INSTDIR\locales\*.pak"
  RMDir "$INSTDIR\locales"

  Delete "$INSTDIR\swiftshader\libEGL.dll"
  Delete "$INSTDIR\swiftshader\libGLESv2.dll"
  RMDir "$INSTDIR\swiftshader"

  ; resources\ is reused by v3 for mcp.js, so only v2's own entries go.
  RMDir /r "$INSTDIR\resources\app.asar.unpacked"
  Delete "$INSTDIR\resources\app-update.yml"
  Delete "$INSTDIR\resources\elevate.exe"
  Delete "$INSTDIR\resources\logo.png"
  Delete "$INSTDIR\resources\app.asar"
  legacy_done:
FunctionEnd

Section "Install Glyph" SecMain
  SetOutPath "$INSTDIR"

  Call CloseRunningGui
  Call RemoveLegacyElectronFiles

  ; glyph-cli.exe and glyph-mcp.exe are never closed: they may be holding SSH
  ; sessions, tunnels, transfers or an MCP client. A copy that is in use is
  ; renamed aside and keeps running on its old file; the new version is used
  ; the next time it starts. Glyph.exe is listed too for the cases above where
  ; the window was deliberately left open or could not be closed.
  Push "$INSTDIR\Glyph.exe"
  Call SetAsideIfLocked
  Push "$INSTDIR\glyph-cli.exe"
  Call SetAsideIfLocked
  Push "$INSTDIR\glyph-mcp.exe"
  Call SetAsideIfLocked

  File "/oname=Glyph.exe" "..\dist\stage\Glyph.exe"
  File "/oname=glyph-cli.exe" "..\dist\stage\glyph-cli.exe"
  File "/oname=glyph-mcp.exe" "..\dist\stage\glyph-mcp.exe"
  File "/oname=logo.png" "..\assets\logo.png"
  File "/oname=logo.ico" "..\assets\logo.ico"

  CreateDirectory "$INSTDIR\resources"
  File "/oname=resources\mcp.js" "..\scripts\legacy-mcp-shim.cjs"

  WriteUninstaller "$INSTDIR\Uninstall Glyph.exe"

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "DisplayName" "Glyph"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "Publisher" "TheLunatic1 (Salman Toha)"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "DisplayIcon" "$INSTDIR\Glyph.exe,0"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "UninstallString" '"$INSTDIR\Uninstall Glyph.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph" "NoRepair" 1

  CreateDirectory "$SMPROGRAMS\Glyph"
  CreateShortcut "$SMPROGRAMS\Glyph\Glyph.lnk" "$INSTDIR\Glyph.exe" "" "$INSTDIR\Glyph.exe" 0
  CreateShortcut "$SMPROGRAMS\Glyph\Glyph Terminal (TUI).lnk" "$INSTDIR\glyph-cli.exe" "tui" "$INSTDIR\Glyph.exe" 0
  CreateShortcut "$SMPROGRAMS\Glyph\Uninstall Glyph.lnk" "$INSTDIR\Uninstall Glyph.exe" "" "$INSTDIR\Uninstall Glyph.exe" 0
  CreateShortcut "$DESKTOP\Glyph.lnk" "$INSTDIR\Glyph.exe" "" "$INSTDIR\Glyph.exe" 0
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'
SectionEnd

Function .onInstSuccess
  IfSilent LaunchApp
  StrCmp $IsUpdated "1" LaunchApp
  StrCmp $ForceRun "1" LaunchApp DoneLaunch
  LaunchApp:
    Exec '"$INSTDIR\Glyph.exe"'
  DoneLaunch:
FunctionEnd

; Older copies set aside by an update (<name>.exe.old.<ticks>, see
; SetAsideIfLocked) may still be running: their process kept its file when it
; was renamed.
; In:  "list" or "end".
; Out: "list": "1" if one of those copies is still running, otherwise "0".
;      "end":  ends every one that is running; "1" if one could not be ended.
Function un.SetAsideCopies
  Exch $R0
  Push $R1
  Push $R2
  Push $R3
  Push $R4
  StrCpy $R3 "0"
  ClearErrors
  FindFirst $R1 $R2 "$INSTDIR\*.exe.old.*"
  aside_loop:
    IfErrors aside_end
    StrCmp $R2 "" aside_end
    Push "$INSTDIR\$R2"
    StrCmp $R0 "end" aside_kill
      Call un.IsLocked
      Goto aside_result
    aside_kill:
      Call un.EndProgram
    aside_result:
    Pop $R4
    StrCmp $R4 "0" +2
      StrCpy $R3 "1"
    ClearErrors
    FindNext $R1 $R2
    Goto aside_loop
  aside_end:
  FindClose $R1
  StrCpy $R0 $R3
  Pop $R4
  Pop $R3
  Pop $R2
  Pop $R1
  Exch $R0
FunctionEnd

; Removing Glyph means its programs in $INSTDIR have to stop. Say which ones
; are running and what that costs before ending anything; Cancel keeps Glyph
; installed and running. A silent uninstall (/S) cannot ask and goes ahead.
Function un.StopInstalledPrograms
  Push $R0
  Push $R1

  un_check:
    StrCpy $R1 ""
    Push "$INSTDIR\Glyph.exe"
    Call un.IsLocked
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "$R1  - Glyph (desktop app)$\r$\n"
    Push "$INSTDIR\glyph-cli.exe"
    Call un.IsLocked
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "$R1  - glyph-cli (terminal sessions, tunnels, transfers)$\r$\n"
    Push "$INSTDIR\glyph-mcp.exe"
    Call un.IsLocked
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "$R1  - glyph-mcp (connection used by an AI client)$\r$\n"
    Push "list"
    Call un.SetAsideCopies
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "$R1  - an older copy of Glyph, glyph-cli or glyph-mcp that kept running during an update$\r$\n"
    StrCmp $R1 "" un_stop_done

    MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "These Glyph programs are still running from this folder:$\r$\n$\r$\n$R1$\r$\nUninstalling ends them, which disconnects their open sessions, tunnels and transfers.$\r$\n$\r$\nClick OK to end them and uninstall, or Cancel to keep Glyph installed." /SD IDOK IDOK un_stop
    Abort "Uninstall was cancelled because Glyph is still running."

  un_stop:
    ; Let the desktop app close its window normally before anything is ended.
    Push "$INSTDIR\Glyph.exe"
    Push "close"
    Call un.SignalProgram
    Push "$INSTDIR\Glyph.exe"
    Push 12
    Call un.WaitUnlocked
    Pop $R0

    StrCpy $R1 "0"
    Push "$INSTDIR\Glyph.exe"
    Call un.EndProgram
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "1"
    Push "$INSTDIR\glyph-cli.exe"
    Call un.EndProgram
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "1"
    Push "$INSTDIR\glyph-mcp.exe"
    Call un.EndProgram
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "1"
    Push "end"
    Call un.SetAsideCopies
    Pop $R0
    StrCmp $R0 "0" +2
      StrCpy $R1 "1"
    StrCmp $R1 "0" un_stop_done

    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Some Glyph programs could not be ended automatically.$\r$\n$\r$\nPlease close them yourself, then click Retry. Cancel keeps Glyph installed." /SD IDCANCEL IDRETRY un_check
    Abort "Uninstall was cancelled because Glyph is still running."

  un_stop_done:
  Pop $R1
  Pop $R0
FunctionEnd

Section "Uninstall"
  Call un.StopInstalledPrograms

  Delete "$INSTDIR\Glyph.exe"
  Delete "$INSTDIR\Glyph.exe.old*"
  Delete "$INSTDIR\glyph-cli.exe"
  Delete "$INSTDIR\glyph-cli.exe.old*"
  Delete "$INSTDIR\glyph-mcp.exe"
  Delete "$INSTDIR\glyph-mcp.exe.old*"
  Delete "$INSTDIR\logo.png"
  Delete "$INSTDIR\logo.ico"
  Delete "$INSTDIR\resources\mcp.js"
  RMDir "$INSTDIR\resources"
  Delete "$INSTDIR\Uninstall Glyph.exe"
  RMDir "$INSTDIR"

  Delete "$DESKTOP\Glyph.lnk"
  Delete "$SMPROGRAMS\Glyph\Glyph.lnk"
  Delete "$SMPROGRAMS\Glyph\Glyph Terminal (TUI).lnk"
  Delete "$SMPROGRAMS\Glyph\Uninstall Glyph.lnk"
  RMDir "$SMPROGRAMS\Glyph"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Glyph"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'
SectionEnd
