/** Read-only P5-A surface consumed by the TypeScript host. */
export function sha256(bytes: Buffer): string
export function readLimited(file: string, limit: number): Buffer
export function readState(root: string, limit: number): {
  activeId: string | null
  artifacts: Map<string, string>
}
export function verifySlot(root: string, packageId: string, expectedSha256: string): {
  dllBytes: Buffer
  manifest: { payload: { sha256: string } }
}
