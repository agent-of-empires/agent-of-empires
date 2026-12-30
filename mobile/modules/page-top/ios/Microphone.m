#import "Microphone.h"
#import <AVFoundation/AVFoundation.h>

void AoeAskSystemForMicrophone(void (^then)(BOOL)) {
  [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio
                           completionHandler:^(BOOL allowed) {
                             dispatch_async(dispatch_get_main_queue(), ^{ then(allowed); });
                           }];
}

@implementation AoeSoundConverter {
  AVAudioFormat *_one;
  AVAudioFormat *_page;
  AVAudioConverter *_converter;
}

- (instancetype)initFromFormat:(AVAudioFormat *)format {
  // Without a microphone there is no rate and no channel.
  if (!(self = [super init]) || format.sampleRate <= 0 || format.channelCount == 0) return nil;
  if (format.commonFormat != AVAudioPCMFormatFloat32) return nil;
  _one = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:format.sampleRate channels:1];
  _page = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatInt16
                                           sampleRate:AOE_SOUND_RATE
                                             channels:1
                                          interleaved:YES];
  _converter = [[AVAudioConverter alloc] initFromFormat:_one toFormat:_page];
  return _converter ? self : nil;
}

- (NSData *)convert:(AVAudioPCMBuffer *)buffer {
  AVAudioPCMBuffer *one = [[AVAudioPCMBuffer alloc] initWithPCMFormat:_one frameCapacity:MAX(1, buffer.frameLength)];
  one.frameLength = buffer.frameLength;
  // The sum: the voice can be on only one of many channels.
  for (AVAudioFrameCount i = 0; i < buffer.frameLength; i++) {
    float sum = 0;
    for (AVAudioChannelCount c = 0; c < buffer.format.channelCount; c++) {
      sum += buffer.floatChannelData[c][i * buffer.stride];
    }
    one.floatChannelData[0][i] = fmaxf(-1, fminf(1, sum));
  }
  AVAudioFrameCount room = (AVAudioFrameCount)(buffer.frameLength * AOE_SOUND_RATE / _one.sampleRate) + 1024;
  AVAudioPCMBuffer *out = [[AVAudioPCMBuffer alloc] initWithPCMFormat:_page frameCapacity:room];
  __block BOOL given = NO;
  [_converter convertToBuffer:out
                        error:nil
           withInputFromBlock:^AVAudioBuffer *(AVAudioPacketCount count, AVAudioConverterInputStatus *status) {
             *status = given ? AVAudioConverterInputStatus_NoDataNow : AVAudioConverterInputStatus_HaveData;
             if (given) return nil;
             given = YES;
             return one;
           }];
  return [NSData dataWithBytes:out.int16ChannelData[0] length:out.frameLength * sizeof(int16_t)];
}

@end

@implementation AoeMicrophone {
  AVAudioEngine *_engine;
  AVAudioSessionCategory _categoryBefore;
  void (^_take)(NSData *);
  id _changes;
}

- (instancetype)initWithTake:(void (^)(NSData *))take {
  if (!(self = [super init])) return nil;
  AVAudioSession *session = AVAudioSession.sharedInstance;
  _categoryBefore = session.category;
  [session setCategory:AVAudioSessionCategoryPlayAndRecord error:nil];
  [session setActive:YES error:nil];
  _take = take;
  _engine = [AVAudioEngine new];
  __weak AoeMicrophone *weak = self;
  // The engine stops when a headset comes or goes, and can do so right after its start. It waits for this block, so the
  // rest comes later.
  _changes = [NSNotificationCenter.defaultCenter addObserverForName:AVAudioEngineConfigurationChangeNotification
                                                             object:_engine
                                                              queue:nil
                                                         usingBlock:^(NSNotification *change) {
                                                           dispatch_async(dispatch_get_main_queue(), ^{ [weak changed]; });
                                                         }];
  if ([self listen]) return self;
  [self stop];
  return nil;
}

- (void)changed {
  if (_engine && ![self listen]) _take(nil);
}

- (BOOL)listen {
  AVAudioInputNode *input = _engine.inputNode;
  if (!input) return NO;
  [input removeTapOnBus:0];
  AVAudioFormat *format = [input outputFormatForBus:0];
  AoeSoundConverter *converter = [[AoeSoundConverter alloc] initFromFormat:format];
  if (!converter) return NO;
  void (^take)(NSData *) = _take;
  // Both raise when the device has changed since the lines above.
  @try {
    [input installTapOnBus:0
                bufferSize:(AVAudioFrameCount)(format.sampleRate / 10)
                    format:format
                     block:^(AVAudioPCMBuffer *buffer, AVAudioTime *when) {
                       NSData *sound = [converter convert:buffer];
                       dispatch_async(dispatch_get_main_queue(), ^{ take(sound); });
                     }];
    return [_engine startAndReturnError:nil];
  } @catch (NSException *changed) {
    return NO;
  }
}

- (void)stop {
  if (!_engine) return;
  [NSNotificationCenter.defaultCenter removeObserver:_changes];
  [_engine.inputNode removeTapOnBus:0];
  [_engine stop];
  _engine = nil;
  AVAudioSession *session = AVAudioSession.sharedInstance;
  [session setActive:NO withOptions:AVAudioSessionSetActiveOptionNotifyOthersOnDeactivation error:nil];
  [session setCategory:_categoryBefore error:nil];
}

@end
