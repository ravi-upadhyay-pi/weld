import debug from "debug";

export function formatDuration(msValue) {
  return debug.humanize(msValue);
}
