on run {targetTty, later}
  tell application "Ghostty"
    repeat with ghosttyWindow in windows
      repeat with ghosttyTab in tabs of ghosttyWindow
        repeat with ghosttyTerminal in terminals of ghosttyTab
          if (tty of ghosttyTerminal) is targetTty then
            -- The loop's tab is named by its index, which the move changes.
            set tabId to id of ghosttyTab
            set tabWindow to contents of ghosttyWindow
            if later is not "0" then perform action ("move_tab:" & later) on ghosttyTerminal
            select tab (first tab of tabWindow whose id is tabId)
            return "placed"
          end if
        end repeat
      end repeat
    end repeat
    return ""
  end tell
end run
