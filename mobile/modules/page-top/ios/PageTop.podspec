Pod::Spec.new do |s|
  s.name = 'PageTop'
  s.version = '1.0.0'
  s.summary = 'What the app adds to the web view of react-native-webview'
  s.license = 'MIT'
  s.author = 'Agent of Empires'
  s.homepage = 'https://github.com/agent-of-empires/agent-of-empires'
  s.source = { :git => 'https://github.com/agent-of-empires/agent-of-empires.git' }
  s.platforms = { :ios => '16.4' }
  s.static_framework = true
  s.frameworks = 'AVFoundation'
  s.dependency 'React-Core'
  s.dependency 'react-native-webview'
  s.source_files = '*.{h,m}'
  s.private_header_files = '*.h'
end
