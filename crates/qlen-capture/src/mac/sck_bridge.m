#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdatomic.h>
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

@interface QlenSckSession : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    _Atomic bool _active;
}
@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, strong) dispatch_queue_t queue;
@property (nonatomic, assign) QlenSckVideoCallback videoCb;
@property (nonatomic, assign) QlenSckAudioCallback audioCb;
@property (nonatomic, assign) QlenSckErrorCallback errorCb;
@property (nonatomic, assign) void *userCtx;
@property (nonatomic, assign) bool isHdr;
@end

@implementation QlenSckSession

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    (void)stream;
    if (!atomic_load_explicit(&self->_active, memory_order_acquire)
        || !sampleBuffer
        || !CMSampleBufferIsValid(sampleBuffer)) {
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
                NSNumber *statusVal = (__bridge NSNumber *)CFDictionaryGetValue(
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
    if (atomic_load_explicit(&self->_active, memory_order_acquire) && self.errorCb && error) {
        // -3817 is SCStreamErrorUserStopped, which older SDKs do not name.
        const char *utf8 = error.code == -3817 ? "" : [[error localizedDescription] UTF8String];
        self.errorCb(self.userCtx, utf8 ? utf8 : "ScreenCaptureKit stream stopped");
    }
}

@end

static void qlen_display_pixel_dims(SCDisplay *display, uint32_t *outW, uint32_t *outH, double *outScale) {
    uint32_t lw = (uint32_t)MAX(16, (int)display.width);
    uint32_t lh = (uint32_t)MAX(16, (int)display.height);
    uint32_t pw = lw;
    uint32_t ph = lh;
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display.displayID);
    if (mode) {
        size_t mpw = CGDisplayModeGetPixelWidth(mode);
        size_t mph = CGDisplayModeGetPixelHeight(mode);
        if (mpw >= 16 && mph >= 16) {
            pw = (uint32_t)mpw;
            ph = (uint32_t)mph;
        }
        CGDisplayModeRelease(mode);
    }
    if (outW) *outW = pw;
    if (outH) *outH = ph;
    if (outScale) *outScale = (lw > 0) ? ((double)pw / (double)lw) : 1.0;
}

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
        double displayScale = 1.0;
        if (chosenDisplay) {
            qlen_display_pixel_dims(chosenDisplay, &cfgW, &cfgH, &displayScale);
        }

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
            // Match the backing scale factor of the display containing this window.
            double winScale = displayScale;
            CGPoint center = CGPointMake(CGRectGetMidX(chosenWin.frame), CGRectGetMidY(chosenWin.frame));
            for (SCDisplay *d in shareable.displays) {
                if (CGRectContainsPoint(d.frame, center)) {
                    qlen_display_pixel_dims(d, NULL, NULL, &winScale);
                    break;
                }
            }
            if (winScale < 1.0) winScale = 1.0;
            filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:chosenWin];
            cfgW = (uint32_t)MAX(16.0, chosenWin.frame.size.width * winScale);
            cfgH = (uint32_t)MAX(16.0, chosenWin.frame.size.height * winScale);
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
            qlen_display_pixel_dims(chosenDisplay, &cfgW, &cfgH, &displayScale);
        } else {
            if (!chosenDisplay) {
                qlen_write_err(err_buf, err_buf_len, @"No active macOS display found.");
                return NULL;
            }
            filter = [[SCContentFilter alloc] initWithDisplay:chosenDisplay
                                             excludingWindows:excludedSelfWindows];
            qlen_display_pixel_dims(chosenDisplay, &cfgW, &cfgH, &displayScale);
        }

        SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
        if (target_kind == 3 && crop_w >= 16 && crop_h >= 16) {
            // sourceRect is in display logical points; output width/height in physical pixels.
            double safeScale = displayScale >= 1.0 ? displayScale : 1.0;
            cfg.sourceRect = CGRectMake(
                (CGFloat)crop_x / safeScale,
                (CGFloat)crop_y / safeScale,
                (CGFloat)crop_w / safeScale,
                (CGFloat)crop_h / safeScale
            );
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
            // Mac displays have colours of their own. Convert to what the clip says it holds, or it
            // looks wrong elsewhere.
            if (is_hdr) {
                cfg.colorSpaceName = kCGColorSpaceITUR_2100_PQ;
                cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_2020;
                // New in macOS 15. `@available` needs a compiler library that Rust does not link.
                if ([cfg respondsToSelector:NSSelectorFromString(@"setCaptureDynamicRange:")]) {
                    // SCCaptureDynamicRangeHDRCanonicalDisplay
                    [cfg setValue:@2 forKey:@"captureDynamicRange"];
                }
            } else {
                cfg.colorSpaceName = kCGColorSpaceSRGB;
                cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
            }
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
        atomic_store_explicit(&session->_active, true, memory_order_release);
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
            // Stop and drain the serial callback queue so a late start can NEVER UAF user_ctx!
            atomic_store_explicit(&session->_active, false, memory_order_release);
            [stream stopCaptureWithCompletionHandler:^(NSError *error) { (void)error; }];
            if (session.queue) {
                dispatch_sync(session.queue, ^{});
            }
            session.videoCb = NULL;
            session.audioCb = NULL;
            session.errorCb = NULL;
            session.userCtx = NULL;
            qlen_write_err(err_buf, err_buf_len, @"Timed out starting ScreenCaptureKit stream.");
            return NULL;
        }
        if (startErr) {
            atomic_store_explicit(&session->_active, false, memory_order_release);
            if (session.queue) {
                dispatch_sync(session.queue, ^{});
            }
            session.videoCb = NULL;
            session.audioCb = NULL;
            session.errorCb = NULL;
            session.userCtx = NULL;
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
        atomic_store_explicit(&session->_active, false, memory_order_release);
        if (session.stream) {
            dispatch_semaphore_t stopSem = dispatch_semaphore_create(0);
            [session.stream stopCaptureWithCompletionHandler:^(NSError *error) {
                (void)error;
                dispatch_semaphore_signal(stopSem);
            }];
            dispatch_semaphore_wait(stopSem, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
            session.stream = nil;
        }
        // Drain any in-flight callback on the serial queue before Rust drops userCtx/mailbox.
        if (session.queue) {
            dispatch_sync(session.queue, ^{});
        }
        session.videoCb = NULL;
        session.audioCb = NULL;
        session.errorCb = NULL;
        session.userCtx = NULL;
    }
}
