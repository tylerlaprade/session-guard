on run {targetTab}
  tell application "Ghostty"
    repeat with ghosttyWindow in windows
      repeat with ghosttyTab in tabs of ghosttyWindow
        if (id of ghosttyTab) is targetTab and (count of terminals of ghosttyTab) is 1 then return tty of first terminal of ghosttyTab
      end repeat
    end repeat
    return ""
  end tell
end run
