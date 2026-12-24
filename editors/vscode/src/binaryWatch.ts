// Notice the server binary being installed or replaced, so the client can restart without being asked.
import * as fs from "fs";

export interface BinaryWatch {
  dispose(): void;
}

// Calls `onInstalled` once `file` has appeared or changed and then stayed still for `settle` ms: an
// install writes several files, and a symlinked path changes when the thing it points at is replaced.
// Polls (`fs.watchFile`), which works for a path, or a whole folder, that does not exist yet.
export function watchBinary(
  file: string,
  onInstalled: () => void,
  { interval = 2000, settle = 5000 } = {},
): BinaryWatch {
  let timer: NodeJS.Timeout | undefined;
  const listener = (current: fs.Stats) => {
    if (timer) clearTimeout(timer);
    timer = undefined;
    // All zero: the file is not there (removed, or an install is half way).
    if (current.mtimeMs === 0) return;
    timer = setTimeout(onInstalled, settle);
  };
  fs.watchFile(file, { interval, persistent: false }, listener);
  return {
    dispose() {
      if (timer) clearTimeout(timer);
      fs.unwatchFile(file, listener);
    },
  };
}
