#import <Foundation/Foundation.h>

// The extension follows the system's first preferred language, independently of
// the host application's settings. Traditional Chinese can use the Simplified
// Chinese resource; all other unsupported languages fall back to English.
static inline NSString *ShareLanguage(NSArray<NSString *> *preferences) {
    NSString *language = preferences.firstObject.lowercaseString;
    return [language isEqualToString:@"zh"] || [language hasPrefix:@"zh-"] || [language hasPrefix:@"zh_"]
        ? @"zh-Hans" : @"en";
}

static inline NSString *ShareTextInLanguage(NSBundle *extension, NSArray<NSString *> *preferences, NSString *key) {
    NSString *locale = ShareLanguage(preferences);
    for (NSString *candidate in @[locale, @"en"]) {
        NSURL *url = [extension.resourceURL URLByAppendingPathComponent:[candidate stringByAppendingPathExtension:@"lproj"] isDirectory:YES];
        NSBundle *localized = url ? [NSBundle bundleWithURL:url] : nil;
        NSString *copy = [localized localizedStringForKey:key value:nil table:@"Localizable"];
        if (copy && ![copy isEqualToString:key]) return copy;
    }
    return key;
}

static inline NSString *ShareText(NSString *key) {
    return ShareTextInLanguage(NSBundle.mainBundle, NSLocale.preferredLanguages, key);
}
