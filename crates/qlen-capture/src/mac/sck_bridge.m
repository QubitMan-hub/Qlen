#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

typedef void (*QlenSckVideoCallback)(
    void *ctx,
    CVPixelBufferRef pixel_buffer,
    uint32_t width,
    uint32_t height,
    int64_t pts_us,
    bool is_hdr
);

typedef void (*QlenSckAudioCallback)(
    void *ctx,
    const float *interleaved_stereo,
    uint32_t frame_count,
    int64_t pts_us
);

typedef void (*QlenSckErrorCallback)(
    void *ctx,
    const char *err_utf8
);

bool qlen_sck_preflight_access(void) {
    return CGPreflightScreenCaptureAccess();
}

bool qlen_sck_request_access(void) {
    return CGRequestScreenCaptureAccess();
}

static void qlen_write_err(char *buf, size_t len, NSString *msg) {
    if (!buf || len == 0) return;
    const char *utf8 = msg ? [msg UTF8String] : "unknown ScreenCaptureKit error";
    if (!utf8) utf8 = "unknown ScreenCaptureKit error";
    strncpy(buf, utf8, len - 1);
    buf[len - 1] = '\0';
}

@interface QlenSckSession : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, strong) dispatch_queue_t queue;
@property (nonatomic, assign) QlenSckVideoCallback videoCb;
@property (nonatomic, assign) QlenSckAudioCallback audioCb;
@property (nonatomic, assign) QlenSckErrorCallback errorCb;
@property (nonatomic, assign) void *userCtx;
@property (nonatomic, assign) bool isHdr;
@property (nonatomic, assign) bool active;
@end

@implementation QlenSckSession

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    (void)stream;
    if (!self.active || !sampleBuffer || !CMSampleBufferIsValid(sampleBuffer)) {
        return;
    }

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    int64_t ptsUs = 0;
    if (CMTIME_IS_VALID(pts) && pts.timescale > 0) {
        ptsUs = (int64_t)(((__int128)pts.value * 1000000) / pts.timescale);
    }

    if (type == SCStreamOutputTypeScreen) {
        if (!self.videoCb) return;

        // Ignore compositor idle/suspended status packets that carry no updated frame.
        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
        if (attachments && CFArrayGetCount(attachments) > 0) {
            CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
            if (dict) {
                NSNumber *statusVal = (NSNumber *)CFDictionaryGetValue(
                    dict, (__bridge const void *)SCStreamFrameInfoStatus
                );
                if (statusVal && [statusVal integerValue] != SCFrameStatusComplete) {
                    return;
                }
            }
        }

        CVImageBufferRef imageBuf = CMSampleBufferGetImageBuffer(sampleBuffer);
        if (!imageBuf) return;

        // Retain the zero-copy IOSurface-backed CVPixelBufferRef for Rust MacGpuFrame ownership.
        CFRetain(imageBuf);
        uint32_t w = (uint32_t)CVPixelBufferGetWidth(imageBuf);
        uint32_t h = (uint32_t)CVPixelBufferGetHeight(imageBuf);
        self.videoCb(self.userCtx, (CVPixelBufferRef)imageBuf, w, h, ptsUs, self.isHdr);
    } else if (type == SCStreamOutputTypeAudio) {
        if (!self.audioCb) return;

        CMFormatDescriptionRef fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer);
        if (!fmtDesc) return;
        const AudioStreamBasicDescription *asbd =
            CMAudioFormatDescriptionGetStreamBasicDescription(fmtDesc);
        if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM) return;

        CMItemCount numFrames = CMSampleBufferGetNumSamples(sampleBuffer);
        if (numFrames <= 0) return;

        size_t ablSize = 0;
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer, &ablSize, NULL, 0, NULL, NULL, 0, NULL
        );
        if (ablSize == 0) return;

        AudioBufferList *abl = (AudioBufferList *)malloc(ablSize);
        if (!abl) return;

        CMBlockBufferRef blockBuf = NULL;
        OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            NULL,
            abl,
            ablSize,
            NULL,
            NULL,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &blockBuf
        );

        if (st == noErr && abl->mNumberBuffers > 0) {
            uint32_t frames = (uint32_t)numFrames;
            float *stereo = (float *)calloc((size_t)frames * 2, sizeof(float));
            if (stereo) {
                bool isFloat = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
                bool isNonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;

                if (isFloat && isNonInterleaved) {
                    const float *ch0 = (const float *)abl->mBuffers[0].mData;
                    const float *ch1 = (abl->mNumberBuffers > 1)
                        ? (const float *)abl->mBuffers[1].mData
                        : ch0;
                    uint32_t avail0 = ch0 ? (abl->mBuffers[0].mDataByteSize / sizeof(float)) : 0;
                    uint32_t avail1 = ch1
                        ? ((abl->mNumberBuffers > 1 ? abl->mBuffers[1].mDataByteSize : abl->mBuffers[0].mDataByteSize) / sizeof(float))
                        : 0;
                    uint32_t count = frames;
                    if (avail0 < count) count = avail0;
                    if (avail1 < count) count = avail1;
                    for (uint32_t i = 0; i < count; i++) {
                        stereo[i * 2] = ch0[i];
                        stereo[i * 2 + 1] = ch1[i];
                    }
                    if (count > 0) {
                        self.audioCb(self.userCtx, stereo, count, ptsUs);
                    }
                } else if (isFloat && !isNonInterleaved) {
                    const float *src = (const float *)abl->mBuffers[0].mData;
                    uint32_t ch = asbd->mChannelsPerFrame > 0 ? asbd->mChannelsPerFrame : 2;
                    uint32_t availFrames = src
                        ? (abl->mBuffers[0].mDataByteSize / (sizeof(float) * ch))
                        : 0;
                    uint32_t count = frames < availFrames ? frames : availFrames;
                    for (uint32_t i = 0; i < count; i++) {
                        float l = src[i * ch];
                        float r = (ch > 1) ? src[i * ch + 1] : l;
                        stereo[i * 2] = l;
                        stereo[i * 2 + 1] = r;
                    }
                    if (count > 0) {
                        self.audioCb(self.userCtx, stereo, count, ptsUs);
                    }
                }
                free(stereo);
            }
        }

        if (blockBuf) CFRelease(blockBuf);
        free(abl);
    }
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    if (self.active && self.errorCb && error) {
        const char *utf8 = [[error localizedDescription] UTF8String];
        self.errorCb(self.userCtx, utf8 ? utf8 : "ScreenCaptureKit stream stopped");
    }
}

@end

void *qlen_sck_start(
    uint32_t target_kind,   // 0=display, 1=window, 2=app_pid, 3=region
    uint32_t display_id,
    uint32_t window_id,
    int32_t target_pid,
    int32_t crop_x,
    int32_t crop_y,
    uint32_t crop_w,
    uint32_t crop_h,
    uint32_t fps,
    bool capture_cursor,
    bool is_hdr,
    bool capture_video,
    bool capture_audio,
    int32_t self_pid,
    QlenSckVideoCallback video_cb,
    QlenSckAudioCallback audio_cb,
    QlenSckErrorCallback error_cb,
    void *user_ctx,
    uint32_t *out_width,
    uint32_t *out_height,
    char *err_buf,
    size_t err_buf_len
) {
    @autoreleasepool {
        if (!CGPreflightScreenCaptureAccess()) {
            CGRequestScreenCaptureAccess();
            qlen_write_err(
                err_buf,
                err_buf_len,
                @"macOS Screen Recording permission is not granted. Enable Qlen in System Settings > Privacy & Security > Screen & System Audio Recording and retry."
            );
            return NULL;
        }

        __block SCShareableContent *shareable = nil;
        __block NSError *contentErr = nil;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);

        [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                                   onScreenWindowsOnly:YES
                                                     completionHandler:^(SCShareableContent *content, NSError *error) {
            shareable = content;
            contentErr = error;
            dispatch_semaphore_signal(sem);
        }];

        if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
            qlen_write_err(err_buf, err_buf_len, @"Timed out querying ScreenCaptureKit shareable content.");
            return NULL;
        }
        if (contentErr || !shareable) {
            qlen_write_err(
                err_buf,
                err_buf_len,
                contentErr ? [contentErr localizedDescription] : @"ScreenCaptureKit returned empty shareable content."
            );
            return NULL;
        }

        // Always exclude Qlen's own floating HUD windows from display/app capture.
        NSMutableArray<SCWindow *> *excludedSelfWindows = [NSMutableArray array];
        for (SCWindow *w in shareable.windows) {
            if (w.owningApplication && w.owningApplication.processID == self_pid) {
                [excludedSelfWindows addObject:w];
            }
        }

        SCDisplay *chosenDisplay = shareable.displays.firstObject;
        for (SCDisplay *d in shareable.displays) {
            if (d.displayID == display_id) {
                chosenDisplay = d;
                break;
            }
        }

        SCContentFilter *filter = nil;
        uint32_t cfgW = 1920;
        uint32_t cfgH = 1080;

        if (target_kind == 1) {
            SCWindow *chosenWin = nil;
            for (SCWindow *w in shareable.windows) {
                if ((uint32_t)w.windowID == window_id) {
                    chosenWin = w;
                    break;
                }
            }
            if (!chosenWin) {
                qlen_write_err(err_buf, err_buf_len, @"Selected macOS window is no longer on screen.");
                return NULL;
            }
            filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:chosenWin];
            cfgW = (uint32_t)MAX(16.0, chosenWin.frame.size.width * 2.0);
            cfgH = (uint32_t)MAX(16.0, chosenWin.frame.size.height * 2.0);
        } else if (target_kind == 2) {
            if (!chosenDisplay) {
                qlen_write_err(err_buf, err_buf_len, @"No active macOS display found for app capture.");
                return NULL;
            }
            SCRunningApplication *chosenApp = nil;
            for (SCRunningApplication *app in shareable.applications) {
                if (app.processID == target_pid) {
                    chosenApp = app;
                    break;
                }
            }
            if (!chosenApp) {
                qlen_write_err(err_buf, err_buf_len, @"Target application PID not found in ScreenCaptureKit.");
                return NULL;
            }
            filter = [[SCContentFilter alloc] initWithDisplay:chosenDisplay
                                        includingApplications:@[chosenApp]
                                             exceptingWindows:excludedSelfWindows];
            cfgW = (uint32_t)MAX(16, (int)chosenDisplay.width);
            cfgH = (uint32_t)MAX(16, (int)chosenDisplay.height);
        } else {
            if (!chosenDisplay) {
                qlen_write_err(err_buf, err_buf_len, @"No active macOS display found.");
                return NULL;
            }
            filter = [[SCContentFilter alloc] initWithDisplay:chosenDisplay
                                             excludingWindows:excludedSelfWindows];
            cfgW = (uint32_t)MAX(16, (int)chosenDisplay.width);
            cfgH = (uint32_t)MAX(16, (int)chosenDisplay.height);
        }

        SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
        if (target_kind == 3 && crop_w >= 16 && crop_h >= 16) {
            cfg.sourceRect = CGRectMake((CGFloat)crop_x, (CGFloat)crop_y, (CGFloat)crop_w, (CGFloat)crop_h);
            cfgW = crop_w;
            cfgH = crop_h;
        }
        // Keep even dimensions required by H.264/HEVC/AV1 NV12/P010 hardware encoders.
        cfgW = (cfgW & ~1u);
        cfgH = (cfgH & ~1u);
        if (cfgW < 16) cfgW = 16;
        if (cfgH < 16) cfgH = 16;

        if (capture_video) {
            cfg.width = cfgW;
            cfg.height = cfgH;
            uint32_t safeFps = fps < 15 ? 15 : (fps > 240 ? 240 : fps);
            cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)safeFps);
            cfg.showsCursor = capture_cursor;
            cfg.queueDepth = 4;
            cfg.pixelFormat = is_hdr
                ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        } else {
            // Audio-only SCStream: minimal video footprint to avoid wasting GPU bandwidth.
            cfg.width = 16;
            cfg.height = 16;
            cfg.minimumFrameInterval = CMTimeMake(1, 2);
            cfg.showsCursor = NO;
            cfg.queueDepth = 1;
        }

        if (capture_audio) {
            cfg.capturesAudio = YES;
            cfg.sampleRate = 48000;
            cfg.channelCount = 2;
            cfg.excludesCurrentProcessAudio = YES;
        } else {
            cfg.capturesAudio = NO;
        }

        QlenSckSession *session = [[QlenSckSession alloc] init];
        session.videoCb = video_cb;
        session.audioCb = audio_cb;
        session.errorCb = error_cb;
        session.userCtx = user_ctx;
        session.isHdr = is_hdr;
        session.active = true;
        session.queue = dispatch_queue_create("com.qubitman.Qlen.sck", DISPATCH_QUEUE_SERIAL);

        SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:session];
        session.stream = stream;

        NSError *addErr = nil;
        if (capture_video) {
            if (![stream addStreamOutput:session
                                    type:SCStreamOutputTypeScreen
                      sampleHandlerQueue:session.queue
                                   error:&addErr]) {
                qlen_write_err(err_buf, err_buf_len, addErr ? [addErr localizedDescription] : @"addStreamOutput(Screen) failed");
                return NULL;
            }
        }
        if (capture_audio) {
            if (![stream addStreamOutput:session
                                    type:SCStreamOutputTypeAudio
                      sampleHandlerQueue:session.queue
                                   error:&addErr]) {
                qlen_write_err(err_buf, err_buf_len, addErr ? [addErr localizedDescription] : @"addStreamOutput(Audio) failed");
                return NULL;
            }
        }

        __block NSError *startErr = nil;
        dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
        [stream startCaptureWithCompletionHandler:^(NSError *error) {
            startErr = error;
            dispatch_semaphore_signal(startSem);
        }];

        if (dispatch_semaphore_wait(startSem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
            qlen_write_err(err_buf, err_buf_len, @"Timed out starting ScreenCaptureKit stream.");
            return NULL;
        }
        if (startErr) {
            qlen_write_err(err_buf, err_buf_len, [startErr localizedDescription]);
            return NULL;
        }

        if (out_width) *out_width = cfgW;
        if (out_height) *out_height = cfgH;
        return (void *)CFBridgingRetain(session);
    }
}

void qlen_sck_stop(void *raw_handle) {
    if (!raw_handle) return;
    @autoreleasepool {
        QlenSckSession *session = CFBridgingRelease(raw_handle);
        session.active = false;
        session.videoCb = NULL;
        session.audioCb = NULL;
        session.errorCb = NULL;
        if (session.stream) {
            dispatch_semaphore_t stopSem = dispatch_semaphore_create(0);
            [session.stream stopCaptureWithCompletionHandler:^(NSError *error) {
                (void)error;
                dispatch_semaphore_signal(stopSem);
            }];
            dispatch_semaphore_wait(stopSem, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
            session.stream = nil;
        }
    }
}
