#import "Package.h"
#import <React/RCTUtils.h>
#import <WebKit/WebKit.h>
#import <react-native-webview/RNCWebViewImpl.h>

// Files a page saves go to iOS's share sheet, which has Save to Files. react-native-webview only reports the address of
// a file, and only of one that comes over http. The dashboard and its plugin pages save blobs, which nothing outside
// the page can read.

// One file on its way. WebKit does not keep a download's delegate, so `running` does.
@interface AoePageDownload : NSObject <WKDownloadDelegate>
@end

static NSMutableSet<AoePageDownload *> *running;

@implementation AoePageDownload {
  __weak RNCWebViewImpl *_page;
  NSURL *_folder;
  NSURL *_file;
}

// src/ServerPage.tsx says "deny" for a page that is not in front.
static BOOL inFront(RNCWebViewImpl *page) {
  return page && page.mediaCapturePermissionGrantType != RNCWebViewPermissionGrantType_Deny;
}

static void say(NSString *text) {
  // One at a time: a page may have started many.
  static __weak UIAlertController *shown;
  if (shown) return;
  UIAlertController *alert = [UIAlertController alertControllerWithTitle:@"Not saved"
                                                                 message:text
                                                          preferredStyle:UIAlertControllerStyleAlert];
  [alert addAction:[UIAlertAction actionWithTitle:@"OK" style:UIAlertActionStyleDefault handler:nil]];
  shown = alert;
  [RCTPresentedViewController() presentViewController:alert animated:YES completion:nil];
}

static NSString *const LEFT = @"You left the server before its file arrived. Go back to it and save the file again.";

static NSURL *allFolders(void) {
  return [NSURL fileURLWithPath:[NSTemporaryDirectory() stringByAppendingPathComponent:@"aoe-downloads"] isDirectory:YES];
}

+ (void)take:(WKDownload *)download from:(RNCWebViewImpl *)page {
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    running = [NSMutableSet new];
    // What is left when the app was closed under an open share sheet.
    [NSFileManager.defaultManager removeItemAtURL:allFolders() error:nil];
  });
  AoePageDownload *one = [AoePageDownload new];
  one->_page = page;
  [running addObject:one];
  download.delegate = one;
}

- (void)end {
  if (_folder) [NSFileManager.defaultManager removeItemAtURL:_folder error:nil];
  [running removeObject:self];
}

- (void)download:(WKDownload *)download
    decideDestinationUsingResponse:(NSURLResponse *)response
                 suggestedFilename:(NSString *)suggested
                 completionHandler:(void (^)(NSURL *_Nullable))to {
  if (!inFront(_page)) {
    to(nil);
    say(LEFT);
    return [self end];
  }
  _folder = [allFolders() URLByAppendingPathComponent:NSUUID.UUID.UUIDString isDirectory:YES];
  [NSFileManager.defaultManager createDirectoryAtURL:_folder withIntermediateDirectories:YES attributes:nil error:nil];
  NSString *name = suggested.lastPathComponent;
  if (name.length == 0 || [@[ @"/", @".", @".." ] containsObject:name]) name = @"file";
  _file = [_folder URLByAppendingPathComponent:name isDirectory:NO];
  to(_file);
}

- (void)downloadDidFinish:(WKDownload *)download {
  RNCWebViewImpl *page = _page;
  if (!inFront(page)) {
    say(LEFT);
    return [self end];
  }
  UIActivityViewController *sheet = [[UIActivityViewController alloc] initWithActivityItems:@[ _file ]
                                                                      applicationActivities:nil];
  sheet.completionWithItemsHandler = ^(UIActivityType type, BOOL completed, NSArray *items, NSError *error) {
    // Leaving Save to Files or Messages again leads back to the sheet, which still needs the file.
    if (completed || !type) [self end];
  };
  // An iPad shows it as a bubble, which needs a place.
  sheet.popoverPresentationController.sourceView = page;
  sheet.popoverPresentationController.sourceRect = CGRectMake(CGRectGetMidX(page.bounds), CGRectGetMidY(page.bounds), 0, 0);
  sheet.popoverPresentationController.permittedArrowDirections = 0;
  [RCTPresentedViewController() presentViewController:sheet animated:YES completion:nil];
}

- (void)download:(WKDownload *)download didFailWithError:(NSError *)error resumeData:(NSData *)resumeData {
  if (_file) say(@"The file did not arrive. Try again.");
  [self end];
}

@end

@interface RNCWebViewImpl (PackageEvents)
- (NSMutableDictionary<NSString *, id> *)baseEvent;
@end

static BOOL sameServer(NSURL *a, NSURL *b) {
  return [a.scheme isEqual:b.scheme] && [a.host isEqual:b.host] && (a.port == b.port || [a.port isEqual:b.port]);
}

@implementation RNCWebViewImpl (Downloads)

+ (void)load {
  AoeReplace(self, @[
    @"webView:decidePolicyForNavigationAction:decisionHandler:",
    @"webView:decidePolicyForNavigationResponse:decisionHandler:"
  ]);
  AoeCheckAdded(self, @[
    @"webView:navigationAction:didBecomeDownload:",
    @"webView:navigationResponse:didBecomeDownload:"
  ]);
}

// The names are exchanged, so each of the last lines calls the package's own.
- (void)aoe_webView:(WKWebView *)webView
    decidePolicyForNavigationAction:(WKNavigationAction *)action
                    decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
  if (action.shouldPerformDownload) {
    return decide(inFront(self) ? WKNavigationActionPolicyDownload : WKNavigationActionPolicyCancel);
  }
  // The package compares two addresses to tell the page from a frame in it, and WebKit may have changed one of them.
  // src/links.ts decides about another site, as for a new window.
  NSURL *to = action.request.URL;
  if (action.targetFrame.isMainFrame && ![to isEqual:action.request.mainDocumentURL] &&
      !sameServer(to, [NSURL URLWithString:self.source[@"uri"]])) {
    decide(WKNavigationActionPolicyCancel);
    NSMutableDictionary *event = [self baseEvent];
    event[@"targetUrl"] = to.absoluteString;
    if (self.onOpenWindow) self.onOpenWindow(event);
    return;
  }
  [self aoe_webView:webView decidePolicyForNavigationAction:action decisionHandler:decide];
}

- (void)aoe_webView:(WKWebView *)webView
    decidePolicyForNavigationResponse:(WKNavigationResponse *)navigation
                      decisionHandler:(void (^)(WKNavigationResponsePolicy))decide {
  NSHTTPURLResponse *http = (NSHTTPURLResponse *)navigation.response;
  BOOL isHttp = [http isKindOfClass:NSHTTPURLResponse.class];
  BOOL attached = isHttp && [[http valueForHTTPHeaderField:@"Content-Disposition"].lowercaseString hasPrefix:@"attachment"];
  if ((attached || !navigation.canShowMIMEType) && (!isHttp || http.statusCode < 400)) {
    return decide(inFront(self) ? WKNavigationResponsePolicyDownload : WKNavigationResponsePolicyCancel);
  }
  [self aoe_webView:webView decidePolicyForNavigationResponse:navigation decisionHandler:decide];
}

- (void)webView:(WKWebView *)webView
     navigationAction:(WKNavigationAction *)action
    didBecomeDownload:(WKDownload *)download {
  [AoePageDownload take:download from:self];
}

- (void)webView:(WKWebView *)webView
    navigationResponse:(WKNavigationResponse *)response
     didBecomeDownload:(WKDownload *)download {
  [AoePageDownload take:download from:self];
}

@end
