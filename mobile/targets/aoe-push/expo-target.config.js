/** @type {import('@bacons/apple-targets/app.plugin').ConfigFunction} */
module.exports = (config) => ({
  type: "notification-service",
  name: "AoePushOpener",
  displayName: "Notifications",
  bundleIdentifier: ".notifications",
  deploymentTarget: "16.4",
  entitlements: { "keychain-access-groups": config.ios.entitlements["keychain-access-groups"] },
});
