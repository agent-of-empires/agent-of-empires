Pod::Spec.new do |s|
  s.name = 'AoeMac'
  s.version = '1.0.0'
  s.summary = 'What the app does differently when it runs on a Mac'
  s.license = 'MIT'
  s.author = 'Agent of Empires'
  s.homepage = 'https://github.com/agent-of-empires/agent-of-empires'
  s.source = { :git => 'https://github.com/agent-of-empires/agent-of-empires.git' }
  s.platforms = { :ios => '16.4' }
  s.static_framework = true
  s.dependency 'ExpoModulesCore'
  s.pod_target_xcconfig = { 'DEFINES_MODULE' => 'YES' }
  s.source_files = '*.swift'
end
