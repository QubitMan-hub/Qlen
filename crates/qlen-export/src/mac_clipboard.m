#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#include <stdbool.h>

bool qlen_mac_copy_file_to_pasteboard(const char *path_utf8) {
    if (!path_utf8) return false;
    @autoreleasepool {
        NSString *pathStr = [NSString stringWithUTF8String:path_utf8];
        if (!pathStr || [pathStr length] == 0) return false;
        NSURL *fileUrl = [NSURL fileURLWithPath:pathStr];
        if (!fileUrl) return false;
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (!pb) return false;
        [pb clearContents];
        return [pb writeObjects:@[fileUrl]] ? true : false;
    }
}

bool qlen_mac_copy_text_to_pasteboard(const char *text_utf8) {
    if (!text_utf8) return false;
    @autoreleasepool {
        NSString *str = [NSString stringWithUTF8String:text_utf8];
        if (!str) return false;
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (!pb) return false;
        [pb clearContents];
        return [pb setString:str forType:NSPasteboardTypeString] ? true : false;
    }
}
