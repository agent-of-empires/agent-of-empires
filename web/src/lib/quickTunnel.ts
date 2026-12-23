export function isQuickTunnelHost(hostname: string): boolean {
  return hostname.toLowerCase().endsWith(".trycloudflare.com");
}
