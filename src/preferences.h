#import <CoreAudio/CoreAudio.h>
#import <ServiceManagement/ServiceManagement.h>

static NSUserDefaults *prefs(void) { return NSUserDefaults.standardUserDefaults; }

// Rules are literal. A single pass prevents expansions triggering other rules.
static NSArray *parseRules(NSString *source, BOOL dictionary, NSInteger *errorLine) {
    NSMutableArray *rules = [NSMutableArray array];
    NSMutableSet *seen = [NSMutableSet set];
    NSInteger n = 0;
    NSCharacterSet *space = NSCharacterSet.whitespaceAndNewlineCharacterSet;
    for (NSString *line in [source componentsSeparatedByString:@"\n"]) {
        n++;
        if (![line stringByTrimmingCharactersInSet:space].length) continue;
        NSRange split = [line rangeOfString:@"=>"];
        NSString *key = [(split.length ? [line substringToIndex:split.location] : line)
                          stringByTrimmingCharactersInSet:space];
        NSString *value = split.length ? [[line substringFromIndex:NSMaxRange(split)]
                          stringByTrimmingCharactersInSet:space] : key;
        if (!key.length || !value.length || (!dictionary && !split.length) ||
            [seen containsObject:key.lowercaseString]) {
            *errorLine = n;
            return nil;
        }
        [seen addObject:key.lowercaseString];
        [rules addObject:@[key,value]];
    }
    return [rules sortedArrayUsingComparator:^NSComparisonResult(NSArray *a, NSArray *b) {
        return [@([b[0] length]) compare:@([a[0] length])];
    }];
}

// Only user-saved destination spellings, never snippets or surrounding text.
char *speech_vocabulary(void) {
    NSMutableOrderedSet *terms=[NSMutableOrderedSet orderedSet];
    NSInteger line;
    for (NSString *key in @[@"dictionary",@"learned"]) {
        for (NSArray *pair in parseRules([prefs() stringForKey:key],YES,&line)) {
            NSString *term=pair[1];
            if (term.length<=64 && [term rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].location==NSNotFound)
                [terms addObject:term];
            if (terms.count==64) break;
        }
        if (terms.count==64) break;
    }
    return strdup([[terms.array componentsJoinedByString:@"\n"] UTF8String]);
}

static NSString *expandSnippet(NSString *text, NSArray *snippets) {
    if (!snippets.count) return nil;
    NSString *phrase = [text stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    NSCharacterSet *trailing = [NSCharacterSet characterSetWithCharactersInString:@".!? "];
    for (NSArray *pair in snippets) {
        NSRange key = [phrase rangeOfString:pair[0] options:NSAnchoredSearch|NSCaseInsensitiveSearch];
        if (key.length && ![[[phrase substringFromIndex:NSMaxRange(key)]
                              stringByTrimmingCharactersInSet:trailing] length])
            return [pair[1] stringByReplacingOccurrencesOfString:@"\\n" withString:@"\n"];
    }
    return nil;
}

// Case-insensitive regex matches can change length (e.g. ß and SS).
static NSString *dictionaryKey(NSString *text) {
    return [text stringByFoldingWithOptions:NSCaseInsensitiveSearch locale:nil];
}

static NSString *rewrite(NSString *text, NSArray *dictionary, NSArray *snippets) {
    NSString *expanded = expandSnippet(text,snippets);
    if (expanded) return expanded;
    if (!dictionary.count) return text;
    NSMutableArray *patterns = [NSMutableArray array];
    NSMutableDictionary *values = [NSMutableDictionary dictionary];
    for (NSArray *pair in dictionary) {
        [patterns addObject:[NSRegularExpression escapedPatternForString:pair[0]]];
        NSString *key = dictionaryKey(pair[0]);
        if (!values[key]) values[key] = pair[1];
    }
    NSString *pattern = [NSString stringWithFormat:@"(?<!\\w)(?:%@)(?!\\w)",
                          [patterns componentsJoinedByString:@"|"]];
    NSRegularExpression *regex = [NSRegularExpression regularExpressionWithPattern:pattern
        options:NSRegularExpressionCaseInsensitive error:nil];
    NSMutableString *out = text.mutableCopy;
    for (NSTextCheckingResult *match in [regex matchesInString:text options:0
            range:NSMakeRange(0,text.length)].reverseObjectEnumerator) {
        NSString *value = values[dictionaryKey([text substringWithRange:match.range])];
        if (value) [out replaceCharactersInRange:match.range withString:value];
    }
    return out;
}

static void refreshActivity(void);
static NSString *spokenLanguage;
enum { CustomSpeech=4 };
static NSString *pendingGGUF, *ggufError;
static NSString *customPath(void) { return pendingGGUF ?: [prefs() stringForKey:@"customGGUF"]; }
char *custom_path(void) { return strdup(customPath().UTF8String ?: ""); }
int speech_index(void) {
    if (pendingGGUF) return CustomSpeech;
    NSInteger i=[prefs() integerForKey:@"speechModel"];
    return (i>=0 && i<=2) || (i==CustomSpeech && customPath().length) ? (int)i : 0;
}
static NSString *speechName(void) {
    if (speech_index()==CustomSpeech) return customPath().lastPathComponent;
    return @[@"Parakeet Unified EN",@"Whisper Base",@"Whisper Small"][speech_index()];
}
static NSArray *languageCodes(void) {
    return @[@"",@"en",@"ar",@"bn",@"zh",@"nl",@"fr",@"de",@"gu",@"hi",@"id",@"it",@"ja",@"kn",@"ko",@"ml",@"mr",@"ne",@"fa",@"pl",@"pt",@"pa",@"ru",@"es",@"sv",@"ta",@"te",@"th",@"tr",@"uk",@"ur",@"vi"];
}
char *speech_language(void) {
    if (!speech_index()) return strdup("en");
    NSString *code=[prefs() stringForKey:@"speechLanguage"] ?: @"";
    // Match the picker's Detect language fallback for stale settings.
    return strdup([languageCodes() containsObject:code] ? code.UTF8String : "");
}
static NSArray *retained(NSUserDefaults *store,NSArray *entries) {
    NSInteger limit=[store integerForKey:@"historyLimit"] ?: 50;
    NSInteger days=[store integerForKey:@"historyDays"];
    NSDate *cutoff=days>0 ? [NSDate dateWithTimeIntervalSinceNow:-86400.*days] : nil;
    NSMutableArray *kept=[NSMutableArray array];
    for (NSDictionary *entry in entries) {
        if (cutoff && [entry[@"date"] compare:cutoff]==NSOrderedAscending) continue;
        [kept addObject:entry];
        if (kept.count>=(NSUInteger)limit) break;
    }
    return kept;
}
static BOOL pruneHistory(void) {
    NSArray *old=[prefs() arrayForKey:@"history"];
    NSArray *kept=retained(prefs(),old);
    if (old.count==kept.count) return NO;
    [prefs() setObject:kept forKey:@"history"];
    return YES;
}
static void saveTranscript(NSUserDefaults *store,NSString *text,NSString *raw,NSString *language,double seconds,double decode,double cleanup,BOOL file) {
    if (![store boolForKey:@"saveHistory"]) return;
    NSMutableDictionary *entry=[@{@"date":NSDate.date,@"text":text,@"model":speechName(),@"language":language ?: @"",
        @"seconds":@(seconds),@"decode":@(decode),@"cleanup":@(cleanup),@"file":@(file)} mutableCopy];
    if (raw.length && [store boolForKey:@"saveRaw"]) entry[@"raw"]=raw;
    NSMutableArray *entries = [[store arrayForKey:@"history"] mutableCopy] ?: [NSMutableArray array];
    [entries insertObject:entry atIndex:0];
    [store setObject:retained(store,entries) forKey:@"history"];
}
static void recordActivity(NSUserDefaults *store, NSString *text, double seconds,NSString *raw,double decode,double cleanup) {
    __block NSInteger words = 0;
    [text enumerateSubstringsInRange:NSMakeRange(0,text.length) options:NSStringEnumerationByWords
        usingBlock:^(__unused NSString *word, __unused NSRange range, __unused NSRange enclosing, __unused BOOL *stop) { words++; }];
    [store setInteger:[store integerForKey:@"words"]+words forKey:@"words"];
    [store setInteger:[store integerForKey:@"count"]+1 forKey:@"count"];
    [store setDouble:[store doubleForKey:@"seconds"]+seconds forKey:@"seconds"];
    [store setDouble:[store doubleForKey:@"decodeTotal"]+decode forKey:@"decodeTotal"];
    [store setDouble:[store doubleForKey:@"cleanupTotal"]+cleanup forKey:@"cleanupTotal"];
    [store setInteger:[store integerForKey:@"timedCount"]+1 forKey:@"timedCount"];
    saveTranscript(store,text,raw,spokenLanguage,seconds,decode,cleanup,NO);
}

#include "intelligence.h"
#include "output.h"
#include "context.h"
#include <stdatomic.h>
static atomic_int cleanupStatus;
void cleanup_state(bool ready) { atomic_store(&cleanupStatus, ready ? 1 : -1); }

// Stage codes shared with the Rust session. Negative outcomes never paste.
enum { Expanded, Tag, ApplyRules, SelectionEdit, TagAndPolish, WorkflowOnly, Empty=-1, Learned=-2, InvalidCommand=-3, NoSelection=-4 };
static NSString *prepareOutput(NSString *text,NSInteger mode,BOOL secure,int *stage) {
    if (mode!=LiteralMode && !isTechnicalInput(text,CleanMode)) text=cleanSpeech(text);
    if (!text.length) {
        *stage = Empty;
        return nil;
    }
    BOOL singleSymbol=[prefs() boolForKey:@"spokenFormatting"] &&
        [@[@"comma",@"semicolon",@"colon",@"period",@"slash",@"underscore",@"hyphen",@"backslash"] containsObject:trimSpeech(text).lowercaseString];
    if (mode==LiteralMode || (isTechnicalInput(text,mode) && !singleSymbol) || secure) {
        *stage = ApplyRules;
    } else if (mode==CleanMode && [prefs() boolForKey:@"localModel"] &&
               text.length<=500) {
        *stage = TagAndPolish;
    } else {
        *stage = Tag;
    }
    return text;
}

// Format only languages with explicit rules. Keep English tagging, editing
// commands and workflow transformations out of this path.
static NSString *localizedSpeech(NSString *raw, NSString *lang) {
    if (![@[@"es",@"fr",@"de",@"hi"] containsObject:lang] || isTechnicalInput(raw,CleanMode)) return raw;
    NSString *s=[raw stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (!s.length) return raw;
    s=substitute(s,@"[ \\t]+([.,?!;:।])",@"$1");
    s=substitute(s,@"([,;:])(?=\\p{L})",@"$1 ");
    if ([lang isEqual:@"fr"]) s=substitute(s,@"[  ]*([;:!?])",@" $1");
    BOOL es=[lang isEqual:@"es"];
    BOOL single=![s rangeOfString:@"[.!?] " options:NSRegularExpressionSearch].length;
    BOOL question=single && es && ([s hasPrefix:@"¿"] || [s hasSuffix:@"?"] ||
        [s rangeOfString:@"^(cómo|cuándo|dónde|quién|cuánto|qué)\\b" options:NSRegularExpressionSearch|NSCaseInsensitiveSearch].length);
    if (single && [lang isEqual:@"de"])
        question=[s rangeOfString:@"^(wie|wo|wann|warum|wer|was) +(ist|sind|hat|haben|kann|geht|wird)\\b"
                          options:NSRegularExpressionSearch|NSCaseInsensitiveSearch].length>0;
    BOOL exclaim=es && ([s hasPrefix:@"¡"] || [s hasSuffix:@"!"]);
    NSUInteger first=([s hasPrefix:@"¿"] || [s hasPrefix:@"¡"]) ? 1 : 0;
    if (s.length>first) {
        NSRange r=[s rangeOfComposedCharacterSequenceAtIndex:first];
        NSString *upper=[[s substringWithRange:r] uppercaseStringWithLocale:[NSLocale localeWithLocaleIdentifier:lang]];
        s=[s stringByReplacingCharactersInRange:r withString:upper];
    }
    if (single && (question || exclaim) && [s hasSuffix:@"."] && ![s hasSuffix:@".."])
        s=[s substringToIndex:s.length-1];
    if (es && single && !first && (question || exclaim))
        s=[(exclaim ? @"¡" : @"¿") stringByAppendingString:s];
    if ([lang isEqual:@"hi"] && [s hasSuffix:@"."] && ![s hasSuffix:@".."])
        return [[s substringToIndex:s.length-1] stringByAppendingString:@"।"];
    if ([s rangeOfString:@"[\\p{L}\\p{M}\\p{N}]$" options:NSRegularExpressionSearch].length)
        s=[s stringByAppendingString:exclaim ? @"!" : question ? @"?" : [lang isEqual:@"hi"] ? @"।" : @"."];
    return s;
}

char *prepare_text(const char *raw,const char *lang, int *stage) {
    spokenLanguage=[NSString stringWithUTF8String:lang];
    BOOL localized=sessionMode==CleanMode && ![spokenLanguage isEqual:@"en"];
    if (![spokenLanguage isEqual:@"en"]) {
        sessionMode=LiteralMode;
        sessionFlow=nil;
    }
    NSString *text = [NSString stringWithUTF8String:raw];
    NSInteger line;
    NSString *snippet = expandSnippet(text,parseRules([prefs() stringForKey:@"snippets"],NO,&line));
    if (snippet) {
        *stage = Expanded;
        return strdup(snippet.UTF8String);
    }
    if (sessionMode != LiteralMode) {
        NSString *command = substitute(trimSpeech(text),@"^voxa[, ]+",@"");
        if ([prefs() boolForKey:@"voiceCommands"] && ![command isEqual:trimSpeech(text)]) {
            NSString *lower = command.lowercaseString;
            if ([lower hasPrefix:@"learn "]) {
                *stage = !protectedInput() && learnSpelling(prefs(),[command substringFromIndex:6])
                    ? Learned : InvalidCommand;
                return NULL;
            }
            if (editCommand(lower)) {
                NSString *source = selection();
                NSString *edited = source ? editSelection(command,source) : nil;
                if (!edited.length || [edited isEqual:source]) {
                    *stage = source ? InvalidCommand : NoSelection;
                    return NULL;
                }
                editSource = source;
                *stage = SelectionEdit;
                return strdup(edited.UTF8String);
            }
        }
    }
    BOOL secure=protectedInput();
    if (localized && !secure) text=localizedSpeech(text,spokenLanguage);
    NSString *prepared=prepareOutput(text,sessionMode,secure,stage);
    if (secure) sessionFlow=nil;
    if (*stage==ApplyRules && sessionFlow && sessionMode!=LiteralMode) *stage=WorkflowOnly;
    return prepared ? strdup(prepared.UTF8String) : NULL;
}

char *finish_text(const char *raw, double seconds, bool expanded,const char *original,double decode,double cleanup,bool completed) {
    lastWasSnippet = expanded;
    NSTimeInterval start=NSProcessInfo.processInfo.systemUptime;
    NSString *text = [NSString stringWithUTF8String:raw];
    if (!expanded && !completed) {
        text = completeOutput(text,sessionMode,sessionFlow);
    }
    if (!protectedInput()) {
        recordActivity(prefs(),text,seconds,[NSString stringWithUTF8String:original],decode,cleanup+NSProcessInfo.processInfo.systemUptime-start);
        refreshActivity();
    }
    return strdup(text.UTF8String);
}

void sound(bool start) {
    if ([prefs() boolForKey:@"sounds"])
        [[NSSound soundNamed:start ? @"Tink" : @"Pop"] play];
}

static NSString *deviceString(AudioDeviceID device, AudioObjectPropertySelector key) {
    AudioObjectPropertyAddress address = {key,kAudioObjectPropertyScopeGlobal,kAudioObjectPropertyElementMain};
    CFStringRef value = NULL;
    UInt32 size = sizeof(value);
    if (AudioObjectGetPropertyData(device,&address,0,NULL,&size,&value)) return nil;
    return CFBridgingRelease(value);
}

static void populateInputs(NSPopUpButton *menu) {
    NSString *uid = [prefs() stringForKey:@"input"];
    [menu removeAllItems];
    [menu addItemWithTitle:@"System default"];
    AudioObjectPropertyAddress address = {kAudioHardwarePropertyDevices,kAudioObjectPropertyScopeGlobal,kAudioObjectPropertyElementMain};
    UInt32 size = 0;
    if (!AudioObjectGetPropertyDataSize(kAudioObjectSystemObject,&address,0,NULL,&size) && size) {
        NSMutableData *data = [NSMutableData dataWithLength:size];
        AudioDeviceID *devices = data.mutableBytes;
        if (!AudioObjectGetPropertyData(kAudioObjectSystemObject,&address,0,NULL,&size,devices)) {
            address.mSelector = kAudioDevicePropertyStreams;
            address.mScope = kAudioObjectPropertyScopeInput;
            for (NSUInteger i=0; i<size/sizeof(AudioDeviceID); i++) {
                UInt32 bytes = 0;
                if (AudioObjectGetPropertyDataSize(devices[i],&address,0,NULL,&bytes) || !bytes) continue;
                NSString *key = deviceString(devices[i],kAudioDevicePropertyDeviceUID);
                NSString *name = deviceString(devices[i],kAudioObjectPropertyName);
                if (!key || !name) continue;
                [menu addItemWithTitle:[NSString stringWithFormat:@"%ld. %@",(long)menu.numberOfItems,name]];
                menu.lastItem.representedObject = key;
                if ([uid isEqual:key]) [menu selectItem:menu.lastItem];
            }
        }
    }
    if (uid && !menu.selectedItem.representedObject) {
        [menu addItemWithTitle:@"Selected device disconnected"];
        menu.lastItem.representedObject = uid;
        [menu selectItem:menu.lastItem];
    }
}

static NSTextField *modelLabel, *loginNote;
static NSButton *verifyButton, *installButton, *removeButton, *loginButton;
static NSPopUpButton *inputs;
static void updateStatus(void);
static int modelStatus;
static BOOL sessionBusy,importBusy,resident,meetingBusy,meetingLive;
static NSTimeInterval lastSpeechUse;
static NSPopUpButton *speechPicker,*languagePicker;
static NSButton *fileButton,*unloadButton;
static NSTextField *homeModel;
static NSString *importPath;
char *import_path(void) {return importPath ? strdup(importPath.fileSystemRepresentation) : NULL;}
char *import_options(void) {return strdup(optionsJSON(CleanMode,nil,YES).UTF8String);}


bool model_disabled(void) { return [prefs() boolForKey:@"modelDisabled"]; }

bool import_cancelled(void);
static void refreshSpeechPicker(void);
static void refreshModel(void) {
    modelLabel.stringValue = @[@"Checking or installing…", @"Verified  ·  Voxa copy",
        @"Verified  ·  Using Hex’s copy", @"Removed  ·  Choose Verify to set up again",
        @"Update failed  ·  Check disk space and connection"][modelStatus];
    BOOL custom=speech_index()==CustomSpeech;
    if (custom && modelStatus==1) modelLabel.stringValue=@"Loaded  ·  External GGUF";
    if (modelStatus==4 && ggufError) modelLabel.stringValue=ggufError;
    BOOL available = modelStatus && !sessionBusy && !importBusy && !meetingBusy;
    BOOL ready=modelStatus==1 || modelStatus==2;
    if (ready && !resident) modelLabel.stringValue=@"Unloaded  ·  Reloads on next dictation or import";
    BOOL cancelling=importBusy && import_cancelled();
    if (importBusy) modelLabel.stringValue=cancelling ? @"Cancelling after the current audio segment…" : @"Transcribing audio locally…";
    speechPicker.enabled=available;
    languagePicker.enabled=available && speech_index()!=0;
    homeModel.stringValue=speechName();
    unloadButton.enabled=ready && available && resident;
    fileButton.enabled=importBusy ? !cancelling : (ready && available);
    fileButton.title=importBusy ? @"Cancel import" : @"Transcribe file…";
    verifyButton.enabled = available;
    installButton.title=custom ? @"Replace GGUF…" : @"Install in Voxa";
    installButton.enabled = available && (custom || modelStatus != 1);
    removeButton.title=custom ? @"Forget GGUF…" : @"Remove Voxa Copy…";
    removeButton.enabled = available && (modelStatus == 1 || modelStatus == 4);
}

void speech_memory(bool loaded) {
    resident=loaded;
    lastSpeechUse=NSProcessInfo.processInfo.systemUptime;
    refreshModel();
}
void model_state(int status) {
    if (!status) ggufError=nil;
    if (status==1 && pendingGGUF) {
        [prefs() setObject:pendingGGUF forKey:@"customGGUF"];
        [prefs() setInteger:CustomSpeech forKey:@"speechModel"];
        pendingGGUF=nil;
        refreshSpeechPicker();
    } else if (status==3 && speech_index()==CustomSpeech) {
        [prefs() removeObjectForKey:@"customGGUF"];
        [prefs() setInteger:0 forKey:@"speechModel"];
        refreshSpeechPicker();
    }
    resident=status==1 || status==2;
    lastSpeechUse=NSProcessInfo.processInfo.systemUptime;
    modelStatus = status;
    if (status && status != 4) [prefs() setBool:status == 3 forKey:@"modelDisabled"];
    refreshModel();
    updateStatus();
}

void custom_error(const char *message) {
    ggufError=[NSString stringWithUTF8String:message];
    pendingGGUF=nil;
    refreshSpeechPicker();
    model_state(4);
}

static void refreshLogin(void) {
    if (@available(macOS 13.0,*)) {
        SMAppServiceStatus status = SMAppService.mainAppService.status;
        loginButton.state = status == SMAppServiceStatusEnabled || status == SMAppServiceStatusRequiresApproval;
        loginNote.stringValue = status == SMAppServiceStatusRequiresApproval ?
            @"Allow Voxa under System Settings → General → Login Items." : @"";
    } else {
        loginButton.enabled = NO;
        loginNote.stringValue = @"Requires macOS 13 or later.";
    }
}

static void changeModel(NSButton *sender) {
    if (sender.tag == 16) {
        NSAlert *alert = [NSAlert new];
        alert.messageText = [NSString stringWithFormat:@"Remove Voxa’s %@ model?",speechName()];
        alert.informativeText = @"Dictation will stop until you set up the model again. Hex’s files stay in place.";
        if (speech_index()==CustomSpeech) {
            alert.messageText=@"Forget this GGUF?";
            alert.informativeText=@"The original file stays on disk. Choose a speech model to resume dictation.";
        }
        [alert addButtonWithTitle:@"Cancel"];
        [alert addButtonWithTitle:@"Remove"];
        if ([alert runModal] != NSAlertSecondButtonReturn) return;
    }
    voxa_event((int)sender.tag);
}
