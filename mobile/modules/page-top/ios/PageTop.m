#import <React/RCTUtils.h>
#import <WebKit/WebKit.h>
#import <objc/runtime.h>
#import <react-native-webview/RNCWebViewImpl.h>

// react-native-webview has no setting for any of these yet (react-native-webview#4051 for the first).

// The class it shows a page in.
@interface RNCWKWebView : WKWebView
@end

// Its parent view, which has the page's settings.
@interface RNCWebViewImpl (Package)
- (WKWebView *)webView;
@end

@interface RNCWebViewImpl (InFront)
- (BOOL)aoe_inFront;
- (void)aoe_endRecording;
@end

// Ends a recording that starts while its page is not in front. A request from just before can still get through.
@interface AoeRecordingWatch : NSObject
@end

@implementation AoeRecordingWatch

- (void)observeValueForKeyPath:(NSString *)path ofObject:(id)page change:(NSDictionary *)change context:(void *)context {
  RNCWebViewImpl *view = (RNCWebViewImpl *)[page superview];
  BOOL records = [page microphoneCaptureState] != WKMediaCaptureStateNone || [page cameraCaptureState] != WKMediaCaptureStateNone;
  if (records && [view isKindOfClass:RNCWebViewImpl.class] && !view.aoe_inFront) [view aoe_endRecording];
}

@end

@implementation RNCWKWebView (PageTop)

// iOS 26 and later blur and tint what a scroll view shows behind the clock. The page paints that strip itself.
- (void)didMoveToWindow {
  [super didMoveToWindow];
  if (@available(iOS 26.0, *)) self.scrollView.topEdgeEffect.hidden = YES;
  static char key;
  if (objc_getAssociatedObject(self, &key)) return;
  AoeRecordingWatch *watch = [AoeRecordingWatch new];
  objc_setAssociatedObject(self, &key, watch, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
  for (NSString *path in @[ @"microphoneCaptureState", @"cameraCaptureState" ]) {
    [self addObserver:watch forKeyPath:path options:0 context:nil];
  }
}

@end

// A page's dialogs: with the server's address as their title, and only for the page in front. Only that one records.
@implementation RNCWebViewImpl (PageTop)

+ (void)load {
  for (NSString *name in @[
         @"webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:",
         @"webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:",
         @"webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:",
         @"setMediaCapturePermissionGrantType:"
       ]) {
    Method theirs = class_getInstanceMethod(self, NSSelectorFromString(name));
    Method ours = class_getInstanceMethod(self, NSSelectorFromString([@"aoe_" stringByAppendingString:name]));
    if (!theirs) [NSException raise:NSInternalInconsistencyException format:@"react-native-webview has no %@", name];
    method_exchangeImplementations(theirs, ours);
  }
}

// src/ServerPage.tsx says "deny" for a page that is not in front.
- (BOOL)aoe_inFront {
  return self.mediaCapturePermissionGrantType != RNCWebViewPermissionGrantType_Deny;
}

// WebKit asks for the setting only when a recording starts, and not each time. Ending it makes WebKit ask again.
- (void)aoe_endRecording {
  [self.webView setMicrophoneCaptureState:WKMediaCaptureStateNone completionHandler:^{}];
  [self.webView setCameraCaptureState:WKMediaCaptureStateNone completionHandler:^{}];
}

- (UIAlertController *)aoe_dialog:(NSString *)message from:(WKFrameInfo *)frame {
  // A sandboxed frame has no address of its own.
  NSString *host = frame.securityOrigin.host;
  return [UIAlertController alertControllerWithTitle:host.length > 0 ? host : self.webView.URL.host
                                             message:message
                                      preferredStyle:UIAlertControllerStyleAlert];
}

// The names are exchanged, so the first line calls the package's own.
- (void)aoe_setMediaCapturePermissionGrantType:(RNCWebViewPermissionGrantType)type {
  [self aoe_setMediaCapturePermissionGrantType:type];
  if (!self.aoe_inFront) [self aoe_endRecording];
}

// The package's dialogs once more: its own have an empty title, which can't be set for one that iOS shows a little later.
- (void)aoe_webView:(WKWebView *)webView
    runJavaScriptAlertPanelWithMessage:(NSString *)message
                      initiatedByFrame:(WKFrameInfo *)frame
                     completionHandler:(void (^)(void))done {
  if (!self.aoe_inFront) return done();
  UIAlertController *dialog = [self aoe_dialog:message from:frame];
  [dialog addAction:[UIAlertAction actionWithTitle:@"OK"
                                             style:UIAlertActionStyleDefault
                                           handler:^(UIAlertAction *action) {
                                             done();
                                           }]];
  [RCTPresentedViewController() presentViewController:dialog animated:YES completion:nil];
}

- (void)aoe_webView:(WKWebView *)webView
    runJavaScriptConfirmPanelWithMessage:(NSString *)message
                        initiatedByFrame:(WKFrameInfo *)frame
                       completionHandler:(void (^)(BOOL))done {
  if (!self.aoe_inFront) return done(NO);
  UIAlertController *dialog = [self aoe_dialog:message from:frame];
  [dialog addAction:[UIAlertAction actionWithTitle:@"Cancel"
                                             style:UIAlertActionStyleCancel
                                           handler:^(UIAlertAction *action) {
                                             done(NO);
                                           }]];
  [dialog addAction:[UIAlertAction actionWithTitle:@"OK"
                                             style:UIAlertActionStyleDefault
                                           handler:^(UIAlertAction *action) {
                                             done(YES);
                                           }]];
  [RCTPresentedViewController() presentViewController:dialog animated:YES completion:nil];
}

- (void)aoe_webView:(WKWebView *)webView
    runJavaScriptTextInputPanelWithPrompt:(NSString *)prompt
                              defaultText:(NSString *)text
                         initiatedByFrame:(WKFrameInfo *)frame
                        completionHandler:(void (^)(NSString *))done {
  if (!self.aoe_inFront) return done(nil);
  UIAlertController *dialog = [self aoe_dialog:prompt from:frame];
  [dialog addTextFieldWithConfigurationHandler:^(UITextField *field) {
    field.text = text;
  }];
  __weak UIAlertController *shown = dialog;
  [dialog addAction:[UIAlertAction actionWithTitle:@"Cancel"
                                             style:UIAlertActionStyleCancel
                                           handler:^(UIAlertAction *action) {
                                             done(nil);
                                           }]];
  [dialog addAction:[UIAlertAction actionWithTitle:@"OK"
                                             style:UIAlertActionStyleDefault
                                           handler:^(UIAlertAction *action) {
                                             done(shown.textFields.firstObject.text ?: @"");
                                           }]];
  [RCTPresentedViewController() presentViewController:dialog animated:YES completion:nil];
}

@end
