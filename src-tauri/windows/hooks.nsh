!macro NSIS_HOOK_POSTINSTALL
  CreateShortcut "$DESKTOP\Git Day.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  WriteRegStr HKCU "Software\GitDay" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\GitDay" "Version" "${VERSION}"
!macroend
!macro NSIS_HOOK_POSTUNINSTALL
  Delete "$DESKTOP\Git Day.lnk"
  DeleteRegKey HKCU "Software\GitDay"
!macroend
