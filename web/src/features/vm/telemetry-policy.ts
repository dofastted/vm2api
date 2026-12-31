export function telemetryEnabled(
  policy: Record<string, unknown> | null | undefined
): boolean {
  return policy?.telemetry_disabled === false
}

export type TelemetrySeedFlags = {
  telemetry_disabled: boolean
  disable_nonessential_traffic: boolean
  do_not_track: boolean
}

// Write-side mirrors. Do not read these to decide whether telemetry is on.
export function telemetrySeedFlags(enabled: boolean): TelemetrySeedFlags {
  return {
    telemetry_disabled: !enabled,
    disable_nonessential_traffic: enabled,
    do_not_track: !enabled,
  }
}
