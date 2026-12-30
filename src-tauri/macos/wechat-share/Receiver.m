#import <AppKit/AppKit.h>
#import "ShareLocalization.h"
#include <errno.h>
#include <fcntl.h>
#include <pwd.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

extern int NSExtensionMain(int argc, char **argv);

static const off_t MaxZip = 32 * 1024 * 1024;

static NSError *ShareError(NSString *message) {
    return [NSError errorWithDomain:@"AIMyChats.WeChatShare" code:1
                           userInfo:@{NSLocalizedDescriptionKey: message}];
}

static NSURL *Stage(NSURL *source, NSString *hostIdentifier, NSError **error) {
    const struct passwd *user = getpwuid(getuid());
    if (!user || !source.isFileURL || (source.host.length && ![source.host isEqualToString:@"localhost"])) {
        *error = ShareError(ShareText(@"share.local_file"));
        return nil;
    }
    // NSHomeDirectory points at the extension sandbox, not the user's home.
    NSString *home = [[NSFileManager defaultManager] stringWithFileSystemRepresentation:user->pw_dir
                                                                               length:strlen(user->pw_dir)];
    NSString *support = [home stringByAppendingPathComponent:@"Library/Application Support"];
    NSURL *inbox = [NSURL fileURLWithPath:
        [support stringByAppendingPathComponent:[hostIdentifier stringByAppendingString:@".share-inbox"]]
                            isDirectory:YES];
    struct stat info;
    if ((mkdir(inbox.fileSystemRepresentation, 0700) == -1 && errno != EEXIST)
        || lstat(inbox.fileSystemRepresentation, &info) == -1 || !S_ISDIR(info.st_mode)
        || info.st_uid != getuid() || (info.st_mode & 0077) != 0) {
        *error = ShareError(ShareText(@"share.inbox_unavailable"));
        return nil;
    }
    NSArray *files = [[NSFileManager defaultManager] contentsOfDirectoryAtPath:inbox.path error:NULL];
    if (!files || files.count >= 16) {
        *error = ShareError(ShareText(@"share.inbox_full"));
        return nil;
    }

    BOOL scoped = [source startAccessingSecurityScopedResource];
    int input = open(source.fileSystemRepresentation, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    int output = -1;
    NSURL *partial = nil;
    NSURL *result = nil;
    NSURL *ready = nil;
    NSString *identifier = nil;
    NSString *reason = ShareText(@"share.copy_failed");
    unsigned char buffer[64 * 1024];
    if (input < 0 || fstat(input, &info) != 0 || !S_ISREG(info.st_mode)) goto cleanup;
    if (info.st_size > MaxZip) {
        reason = ShareText(@"share.too_large");
        goto cleanup;
    }
    if (pread(input, buffer, 4, 0) != 4 || memcmp(buffer, "PK\x03\x04", 4)) {
        reason = ShareText(@"share.zip_missing");
        goto cleanup;
    }
    identifier = [NSUUID.UUID.UUIDString.lowercaseString stringByReplacingOccurrencesOfString:@"-" withString:@""];
    partial = [inbox URLByAppendingPathComponent:[identifier stringByAppendingPathExtension:@"part"]];
    ready = [inbox URLByAppendingPathComponent:[identifier stringByAppendingPathExtension:@"zip"]];
    output = open(partial.fileSystemRepresentation, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (output < 0) {
        partial = nil;
        goto cleanup;
    }
    off_t total = 0;
    for (;;) {
        ssize_t count = read(input, buffer, sizeof(buffer));
        if (count < 0 && errno == EINTR) continue;
        if (count < 0) goto cleanup;
        if (count == 0) break;
        total += count;
        if (total > MaxZip) goto cleanup;
        for (ssize_t offset = 0; offset < count;) {
            ssize_t written = write(output, buffer + offset, count - offset);
            if (written < 0 && errno == EINTR) continue;
            if (written <= 0) goto cleanup;
            offset += written;
        }
    }
    if (total != info.st_size || fsync(output) != 0
        || renamex_np(partial.fileSystemRepresentation, ready.fileSystemRepresentation, RENAME_EXCL) != 0) goto cleanup;
    result = ready;
    partial = nil;
cleanup:
    if (output >= 0) close(output);
    if (input >= 0) close(input);
    if (partial) unlink(partial.fileSystemRepresentation);
    if (scoped) [source stopAccessingSecurityScopedResource];
    if (!result) *error = ShareError(reason);
    return result;
}

@interface AIMyChatsShareReceiver : NSViewController
@property (strong) NSTextField *statusLabel;
@property (strong) NSButton *closeButton;
@property BOOL started;
@property BOOL cancelled;
@property BOOL handoffAttempted;
@end

@implementation AIMyChatsShareReceiver
- (void)loadView {
    self.view = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 440, 120)];
    self.preferredContentSize = self.view.frame.size;
    self.statusLabel = [NSTextField wrappingLabelWithString:ShareText(@"share.receiving")];
    self.statusLabel.frame = NSMakeRect(20, 48, 400, 54);
    [self.view addSubview:self.statusLabel];
    self.closeButton = [NSButton buttonWithTitle:ShareText(@"share.cancel") target:self action:@selector(closeShare:)];
    self.closeButton.frame = NSMakeRect(330, 12, 88, 30);
    [self.view addSubview:self.closeButton];
}

- (void)closeShare:(id)sender {
    self.cancelled = YES;
    if (self.handoffAttempted) {
        [self.extensionContext completeRequestReturningItems:@[] completionHandler:nil];
    } else {
        [self.extensionContext cancelRequestWithError:
            [NSError errorWithDomain:NSCocoaErrorDomain code:NSUserCancelledError userInfo:nil]];
    }
}

- (void)showProblem:(NSString *)message {
    self.statusLabel.stringValue = message;
    self.closeButton.title = ShareText(@"share.close");
    self.closeButton.enabled = YES;
}

- (void)viewDidAppear {
    [super viewDidAppear];
    if (self.started) return;
    self.started = YES;
    NSBundle *extension = NSBundle.mainBundle;
    NSString *hostIdentifier = [extension objectForInfoDictionaryKey:@"ShareHostIdentifier"];
    NSString *scheme = [extension objectForInfoDictionaryKey:@"ShareHostScheme"];
    NSURL *host = extension.bundleURL.URLByDeletingLastPathComponent.URLByDeletingLastPathComponent.URLByDeletingLastPathComponent;
    if (!hostIdentifier || !scheme || ![[NSBundle bundleWithURL:host].bundleIdentifier isEqualToString:hostIdentifier]) {
        [self showProblem:ShareText(@"share.host_unknown")];
        return;
    }
    NSMutableArray<NSItemProvider *> *providers = [NSMutableArray array];
    for (NSExtensionItem *item in self.extensionContext.inputItems) {
        if (![item isKindOfClass:NSExtensionItem.class]) continue;
        for (NSItemProvider *provider in item.attachments) {
            if ([provider hasItemConformingToTypeIdentifier:@"public.file-url"]
                || [provider hasItemConformingToTypeIdentifier:@"public.zip-archive"]) [providers addObject:provider];
        }
    }
    if (providers.count != 1) {
        [self showProblem:ShareText(@"share.choose_zip")];
        return;
    }
    // WeChat may remove the original immediately after its provider callback returns.
    void (^receive)(NSURL *) = ^(NSURL *url) {
        NSError *problem = nil;
        NSURL *staged = url ? Stage(url, hostIdentifier, &problem) : nil;
        dispatch_async(dispatch_get_main_queue(), ^{
            if (self.cancelled) {
                if (staged) unlink(staged.fileSystemRepresentation);
                return;
            }
            if (!staged) {
                [self showProblem:problem.localizedDescription ?: ShareText(@"share.file_missing")];
                return;
            }
            self.handoffAttempted = YES;
            self.closeButton.enabled = NO;
            NSURL *wake = [NSURL URLWithString:[NSString stringWithFormat:@"%@://wechat-share", scheme]];
            NSWorkspaceOpenConfiguration *configuration = [NSWorkspaceOpenConfiguration configuration];
            configuration.activates = YES;
            [NSWorkspace.sharedWorkspace openURLs:@[wake] withApplicationAtURL:host
                configuration:configuration
                completionHandler:^(NSRunningApplication *app, NSError *openError) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        if (openError || !app) {
                            [self showProblem:ShareText(@"share.open_failed")];
                        } else {
                            [self.extensionContext completeRequestReturningItems:@[] completionHandler:nil];
                        }
                    });
                }];
        });
    };
    NSItemProvider *provider = providers.firstObject;
    if ([provider hasItemConformingToTypeIdentifier:@"public.file-url"]) {
        [provider loadItemForTypeIdentifier:@"public.file-url" options:nil completionHandler:^(id value, NSError *loadError) {
            NSURL *url = [value isKindOfClass:NSURL.class] ? value : nil;
            if ([value isKindOfClass:NSData.class] && [value length] <= 8192) {
                NSString *uri = [[NSString alloc] initWithData:value encoding:NSUTF8StringEncoding];
                if (uri) url = [NSURL URLWithString:[uri stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet]];
            }
            receive(loadError ? nil : url);
        }];
    } else {
        [provider loadFileRepresentationForTypeIdentifier:@"public.zip-archive"
                                        completionHandler:^(NSURL *url, NSError *loadError) {
            receive(loadError ? nil : url);
        }];
    }
}
@end

int main(int argc, char **argv) { return NSExtensionMain(argc, argv); }
