#import <AVFAudio/AVFAudio.h>

NS_ASSUME_NONNULL_BEGIN

// The system's own question, once; after that its answer. Answers on the main thread.
void AoeAskSystemForMicrophone(void (^then)(BOOL allowed));

// What a page gets, whatever the microphone: one channel of 16 bit.
static const double AOE_SOUND_RATE = 48000;

// Turns buffers of `format` into that.
@interface AoeSoundConverter : NSObject

- (nullable instancetype)initFromFormat:(AVAudioFormat *)format;
- (NSData *)convert:(AVAudioPCMBuffer *)buffer;

@end

// Records until `stop`.
@interface AoeMicrophone : NSObject

// Nil without a microphone. `take` gets sound about ten times a second, on the main thread, and nil when the microphone
// is gone.
- (nullable instancetype)initWithTake:(void (^)(NSData *_Nullable sound))take;
- (void)stop;

@end

NS_ASSUME_NONNULL_END
