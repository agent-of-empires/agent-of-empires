// A pure browser check, apart from api.ts so modules that only ask it need not load the API client.

/** The browser can parse and serialize WebAuthn JSON, which the passkey calls rely on. */
export function passkeysSupported(): boolean {
  return (
    typeof PublicKeyCredential !== "undefined" &&
    typeof PublicKeyCredential.parseRequestOptionsFromJSON === "function" &&
    typeof PublicKeyCredential.parseCreationOptionsFromJSON === "function"
  );
}
