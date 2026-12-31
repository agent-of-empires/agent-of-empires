#import "PageSound.h"
#import "Microphone.h"

// A page that reads nothing for this long is gone, or hangs.
static const double UNREAD_SECONDS = 5;
// Without sound for this long the Mac was asleep.
static const NSTimeInterval SILENT_SECONDS = 5;
// The dashboard stops after five minutes.
static const NSTimeInterval LONGEST_SECONDS = 6 * 60;
// How long a yes waits for the recording it was for.
static const NSTimeInterval START_SECONDS = 5;

// One microphone, one recording.
static __weak AoePageSound *recording;
// Whether the app's own list lies over the pages, and over their Stop.
static BOOL covered;

@implementation AoePageSound {
  __weak UIView<AoeRecordingPage> *_page;
  AoeMicrophone *_microphone;
  // Of the recording that runs, or ran last.
  NSInteger _number;
  NSMutableData *_unread;
  void (^_reader)(id, NSString *);
  // By the clock on the wall, which goes on while the Mac sleeps.
  NSDate *_allowed;
  NSDate *_started;
  NSDate *_heard;
}

// From modules/aoe-mac.
+ (void)load {
  [NSNotificationCenter.defaultCenter addObserverForName:@"AoePagesCovered"
                                                  object:nil
                                                   queue:nil
                                              usingBlock:^(NSNotification *change) {
                                                covered = [change.object boolValue];
                                                if (covered) [recording end];
                                              }];
}

- (instancetype)initWithPage:(UIView<AoeRecordingPage> *)page {
  if (!(self = [super init])) return nil;
  _page = page;
  [NSNotificationCenter.defaultCenter addObserver:self
                                         selector:@selector(sceneLeft:)
                                             name:UISceneDidEnterBackgroundNotification
                                           object:nil];
  return self;
}

- (void)dealloc {
  [_microphone stop];
}

- (void)sceneLeft:(NSNotification *)left {
  if (!_page.window || left.object == _page.window.windowScene) [self end];
}

- (UISceneActivationState)window {
  UIWindowScene *scene = _page.window.windowScene;
  return scene ? scene.activationState : UISceneActivationStateUnattached;
}

- (BOOL)mayRecord {
  BOOL visible = self.window == UISceneActivationStateForegroundActive || self.window == UISceneActivationStateForegroundInactive;
  return visible && !covered && _page.aoe_inFront;
}

- (void)userContentController:(WKUserContentController *)controller
      didReceiveScriptMessage:(WKScriptMessage *)message
                 replyHandler:(void (^)(id, NSString *))reply {
  WKFrameInfo *frame = message.frameInfo;
  if (!frame.isMainFrame || ![_page aoe_isServer:frame.securityOrigin]) return reply(nil, @"refused");
  NSDictionary *body = [message.body isKindOfClass:NSDictionary.class] ? message.body : @{};
  NSString *what = body[@"do"];
  if ([what isEqual:@"ask"]) {
    [self ask:frame
         then:^(NSString *problem) {
           self->_allowed = problem ? nil : NSDate.date;
           reply(nil, problem);
         }];
  } else if ([what isEqual:@"start"]) {
    BOOL allowed = _allowed && -_allowed.timeIntervalSinceNow < START_SECONDS;
    _allowed = nil;
    if (!allowed || !self.mayRecord) return reply(nil, @"away");
    [self start:reply];
  } else if ([what isEqual:@"new page"]) {
    _allowed = nil;
    [self end];
    reply(nil, nil);
  } else if (![body[@"id"] isEqual:@(_number)]) {
    reply(NSNull.null, nil);
  } else if ([what isEqual:@"read"]) {
    [self read:reply];
  } else {
    [self end];
    reply(nil, nil);
  }
}

- (void)ask:(WKFrameInfo *)frame then:(void (^)(NSString *problem))then {
  // A recording may go on behind another program, but not start there. The system's question comes in front of the
  // window too, so this is asked before it.
  if (!self.mayRecord || self.window != UISceneActivationStateForegroundActive) return then(@"away");
  [_page aoe_askForMicrophone:frame
                         then:^(BOOL server) {
                           if (!server) return then(@"server");
                           AoeAskSystemForMicrophone(^(BOOL system) {
                             then(!system ? @"system" : self.mayRecord ? nil : @"away");
                           });
                         }];
}

- (void)start:(void (^)(id, NSString *))reply {
  [recording end];
  [self end];
  _unread = [NSMutableData new];
  __weak AoePageSound *weak = self;
  NSInteger number = ++_number;
  _microphone = [[AoeMicrophone alloc] initWithTake:^(NSData *sound) { [weak take:sound for:number]; }];
  if (!_microphone) return reply(nil, @"none");
  _started = _heard = NSDate.date;
  recording = self;
  reply(@{@"id" : @(number), @"rate" : @(AOE_SOUND_RATE)}, nil);
}

- (void)take:(NSData *)sound for:(NSInteger)number {
  if (!_microphone || number != _number) return;
  BOOL slept = -_heard.timeIntervalSinceNow > SILENT_SECONDS;
  if (!sound || slept || -_started.timeIntervalSinceNow > LONGEST_SECONDS || !self.mayRecord) return [self end];
  _heard = NSDate.date;
  [_unread appendData:sound];
  if (_reader) [self answer];
  else if (_unread.length > UNREAD_SECONDS * AOE_SOUND_RATE * sizeof(int16_t)) [self end];
}

- (void)read:(void (^)(id, NSString *))reply {
  if (!_microphone || _reader) return reply(NSNull.null, nil);
  _reader = reply;
  if (_unread.length > 0) [self answer];
}

- (void)answer {
  void (^reader)(id, NSString *) = _reader;
  NSString *sound = [_unread base64EncodedStringWithOptions:0];
  _reader = nil;
  _unread = [NSMutableData new];
  reader(sound, nil);
}

- (void)end {
  [_microphone stop];
  _microphone = nil;
  _unread = nil;
  void (^reader)(id, NSString *) = _reader;
  _reader = nil;
  if (reader) reader(NSNull.null, nil);
}

@end
