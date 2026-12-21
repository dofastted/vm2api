import { localCragArch } from '../gemini/artifact-grant.mjs'
export { localCragArch }

export function guestCragArch(vm, options = {}) {
  const explicit = String(vm?.runtime?.arch || vm?.node_arch || vm?.arch || '')
    .trim()
    .toLowerCase()
  const nativeArm =
    (options.platform ?? process.platform) === 'linux' && ['arm64', 'aarch64'].includes(options.arch ?? process.arch)
  if (!options.remote && !vm?.node_id && vm?.runtime?.type !== 'kvm' && (nativeArm || !explicit))
    return localCragArch(options)
  return ['arm64', 'aarch64'].includes(explicit) ? 'arm64' : 'amd64'
}
