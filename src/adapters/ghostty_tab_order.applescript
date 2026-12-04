on run
  tell application "Ghostty"
    set positions to {}
    set frontId to ""
    if (count of windows) > 0 then set frontId to id of front window
    set windowOrdinal to 0
    repeat with ghosttyWindow in windows
      set windowOrdinal to windowOrdinal + 1
      set selectedId to ""
      if id of ghosttyWindow is frontId then set selectedId to id of selected tab of ghosttyWindow
      repeat with ghosttyTab in tabs of ghosttyWindow
        set inView to "0"
        if id of ghosttyTab is selectedId then set inView to "1"
        repeat with ghosttyTerminal in terminals of ghosttyTab
          set end of positions to (windowOrdinal as text) & (character id 9) & ((index of ghosttyTab) as text) & (character id 9) & (tty of ghosttyTerminal) & (character id 9) & inView
        end repeat
      end repeat
    end repeat
    set AppleScript's text item delimiters to linefeed
    return positions as text
  end tell
end run
