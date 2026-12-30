#import "ShareLocalization.h"
#include <assert.h>

int main(int argc, const char **argv) {
    @autoreleasepool {
        assert(argc == 2);
        NSBundle *extension = [NSBundle bundleWithPath:@(argv[1])];
        assert(extension);
        for (NSString *locale in @[@"zh", @"zh-Hans", @"zh-CN", @"zh-HK", @"zh-Hant", @"zh-Hant-TW", @"en", @"en-US", @"fr-FR", @"ja-JP"]) {
            BOOL chinese = [locale hasPrefix:@"zh"];
            NSArray *preferred = @[locale];
            NSString *cancel = ShareTextInLanguage(extension, preferred, @"share.cancel");
            NSString *status = ShareTextInLanguage(extension, preferred, @"share.receiving");
            assert([cancel isEqualToString:chinese ? @"取消" : @"Cancel"]);
            assert([status isEqualToString:chinese
                ? @"正在接收微信分享。确认导入前不会上传。"
                : @"Receiving your WeChat share. Nothing is uploaded until you confirm."]);
        }
        assert([ShareTextInLanguage(extension, @[], @"share.close") isEqualToString:@"Close"]);
        assert([ShareTextInLanguage(extension, @[@"fr-FR", @"zh-CN"], @"share.close") isEqualToString:@"Close"]);
        printf("App-owned resource language selection passed for %s\n", extension.bundleIdentifier.UTF8String);
    }
}
