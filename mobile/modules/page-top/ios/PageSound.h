#import <UIKit/UIKit.h>
#import <WebKit/WebKit.h>

NS_ASSUME_NONNULL_BEGIN

// The view of a server's page.
@protocol AoeRecordingPage <NSObject>
- (BOOL)aoe_inFront;
- (BOOL)aoe_isServer:(WKSecurityOrigin *)origin;
// Asks once per server.
- (void)aoe_askForMicrophone:(WKFrameInfo *)frame then:(void (^)(BOOL allowed))then;
@end

// Records for a page whose web view has no microphone of its own: that of an iPhone app on a Mac. The page asks for each
// piece of sound (src/macPage.ts), and only the server's own top page gets an answer.
@interface AoePageSound : NSObject <WKScriptMessageHandlerWithReply>

- (instancetype)initWithPage:(UIView<AoeRecordingPage> *)page;
- (void)end;

@end

NS_ASSUME_NONNULL_END
