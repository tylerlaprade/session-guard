use framework "Foundation"

on run {bundleId}
  set appDefaults to current application's NSUserDefaults's alloc()'s initWithSuiteName:bundleId
  set focused to appDefaults's dataForKey:"Workspace.lastFocusedSession"
  if focused is missing value then return ""
  return (current application's NSString's alloc()'s initWithData:focused encoding:(current application's NSUTF8StringEncoding)) as text
end run
