export const PRIORITY_MAKERS = new Set<string>();

export function isPriorityMaker(peerId: string): boolean {
  return PRIORITY_MAKERS.has(peerId);
}
