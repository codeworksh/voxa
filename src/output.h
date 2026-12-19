// Stored choices are legacy numeric modes or stable workflow UUIDs.
static NSDictionary *sessionFlow;
static NSString *sessionHost;
static NSArray *modeNames(void) {
    return @[@"Clean",@"Literal",@"Developer",@"Casual",@"Professional",@"Notes",@"Prompt"];
}
static NSDictionary *flowFor(NSUserDefaults *store,id choice) {
    return [choice isKindOfClass:NSString.class] ? [store dictionaryForKey:@"workflows"][choice] : nil;
}
static NSInteger baseMode(NSUserDefaults *store,id choice) {
    NSNumber *value=flowFor(store,choice)[@"base"] ?: choice;
    NSInteger mode=[value isKindOfClass:NSNumber.class] ? value.integerValue : CleanMode;
    return mode>=0 && mode<(NSInteger)modeNames().count ? mode : CleanMode;
}
static id outputChoice(NSUserDefaults *store, NSString *bundle, NSString *host) {
    id site=host ? [store dictionaryForKey:@"siteModes"][host] : nil;
    id app=bundle ? [store dictionaryForKey:@"appModes"][bundle] : nil;
    // A removed workflow should behave like the picker's Use default option.
    if ([site isKindOfClass:NSString.class] && !flowFor(store,site)) site=nil;
    if ([app isKindOfClass:NSString.class] && !flowFor(store,app)) app=nil;
    return site ?: app ?: [store objectForKey:@"defaultMode"] ?: @0;
}
static NSString *webHost(NSString *input, BOOL allowBare) {
    NSString *s=[input stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (!s.length || s.length>8192) return nil;
    if (allowBare && ![s rangeOfString:@"^[A-Za-z][A-Za-z0-9+.-]*://" options:NSRegularExpressionSearch].length)
        s=[@"https://" stringByAppendingString:s];
    NSURL *url=[NSURL URLWithString:s];
    if (![@[@"https",@"http"] containsObject:url.scheme.lowercaseString ?: @""] || url.user || url.password) return nil;
    NSString *host=url.host.lowercaseString;
    if ([host hasSuffix:@"."]) host=[host substringToIndex:host.length-1];
    if (!host.length || host.length>253) return nil;
    for (NSString *part in [host componentsSeparatedByString:@"."])
        if (!part.length || part.length>63 || [part hasPrefix:@"-"] || [part hasSuffix:@"-"] ||
            [part rangeOfString:@"[^a-z0-9-]" options:NSRegularExpressionSearch].length) return nil;
    return host;
}
static id outputAttribute(AXUIElementRef node,CFStringRef key) {
    CFTypeRef value=NULL;
    if (node) AXUIElementCopyAttributeValue(node,key,&value);
    return CFBridgingRelease(value);
}
static NSString *browserHost(void) {
    if (!targetWindow || protectedInput()) return nil;
    id url=outputAttribute(targetWindow,kAXDocumentAttribute);
    if ([url isKindOfClass:NSURL.class]) url=[url absoluteString];
    NSString *host=[url isKindOfClass:NSString.class] ? webHost(url,NO) : nil;
    if (host) return host;
    id node=(__bridge id)field;
    NSTimeInterval deadline=NSProcessInfo.processInfo.systemUptime+0.12;
    for (int i=0;node && i<24 && NSProcessInfo.processInfo.systemUptime<deadline;i++) {
        AXUIElementRef element=(__bridge AXUIElementRef)node;
        if ([outputAttribute(element,kAXRoleAttribute) isEqual:@"AXWebArea"]) {
            id address=outputAttribute(element,kAXURLAttribute);
            if ([address isKindOfClass:NSURL.class]) address=[address absoluteString];
            return [address isKindOfClass:NSString.class] ? webHost(address,NO) : nil;
        }
        node=outputAttribute(element,kAXParentAttribute);
    }
    return nil;
}
static void captureChoice(NSString *bundle) {
    sessionHost=nil;
    if ([prefs() dictionaryForKey:@"siteModes"].count && ![prefs() boolForKey:@"copyOnly"] &&
        [@[@"com.apple.Safari",@"com.apple.SafariTechnologyPreview",@"com.google.Chrome",
           @"com.google.Chrome.canary",@"org.mozilla.firefox",@"com.microsoft.edgemac",
           @"com.brave.Browser",@"company.thebrowser.Browser",@"com.vivaldi.Vivaldi",
           @"org.chromium.Chromium",@"app.zen-browser.zen"] containsObject:bundle ?: @""])
        sessionHost=browserHost();
    id choice=outputChoice(prefs(),bundle,sessionHost);
    sessionMode=baseMode(prefs(),choice);
    sessionFlow=protectedInput() ? nil : flowFor(prefs(),choice);
}

static NSString *professionalText(NSString *line) {
    // Consume addresses as whole tokens before looking for words to expand.
    NSRegularExpression *words=[NSRegularExpression regularExpressionWithPattern:
        @"(?<!\\S)\\S*@\\S*|(^hey\\b|\\b(?:i['’](?:m|ll|ve)|(?:can|don|won)['’]t|thx)\\b)"
        options:NSRegularExpressionCaseInsensitive error:NULL];
    NSDictionary *expansions=@{@"hey":@"Hello",@"i'm":@"I am",@"i'll":@"I will",@"i've":@"I have",
        @"can't":@"cannot",@"don't":@"do not",@"won't":@"will not",@"thx":@"thank you"};
    NSMutableString *out=line.mutableCopy;
    for (NSTextCheckingResult *match in [words matchesInString:line options:0 range:NSMakeRange(0,line.length)].reverseObjectEnumerator) {
        NSRange r=[match rangeAtIndex:1];
        if (r.location==NSNotFound) continue;
        NSString *key=[[line substringWithRange:r].lowercaseString stringByReplacingOccurrencesOfString:@"’" withString:@"'"];
        if (expansions[key]) [out replaceCharactersInRange:r withString:expansions[key]];
    }
    return out;
}

static NSString *promptSections(NSString *text) {
    // A lone unmarked word such as "context" may be part of the request.
    NSRegularExpression *labels=[NSRegularExpression regularExpressionWithPattern:
        @"(^|[,. ]+)(context|requirements|constraints|output format|examples)([:, ]+)"
        options:NSRegularExpressionCaseInsensitive error:NULL];
    NSArray *matches=[labels matchesInString:text options:0 range:NSMakeRange(0,text.length)];
    NSMutableString *out=text.mutableCopy;
    for (NSTextCheckingResult *match in matches.reverseObjectEnumerator) {
        NSString *marker=[text substringWithRange:match.range];
        if (matches.count==1 && [marker rangeOfCharacterFromSet:[NSCharacterSet characterSetWithCharactersInString:@",.:"]].location==NSNotFound)
            continue;
        NSString *label=[text substringWithRange:[match rangeAtIndex:2]];
        [out replaceCharactersInRange:match.range withString:
            [NSString stringWithFormat:@"%@%@: ",match.range.location ? @"\n" : @"",label]];
    }
    return out;
}

static NSString *styledText(NSString *text,NSInteger mode) {
    if (mode<=DeveloperMode) return finalPunctuation(text,mode);
    if (!text.length || (![text containsString:@"\n"] && isTechnicalInput(text,mode))) return text;
    NSMutableArray *result=[NSMutableArray array];
    for (NSString *line in [text componentsSeparatedByString:@"\n"]) {
        if (!line.length || [line rangeOfString:@"^\\h*(?:[•*-]|[0-9]+[.)])\\h+" options:NSRegularExpressionSearch].length ||
            isTechnicalInput(line,mode)) { [result addObject:line]; continue; }
        NSString *s=line;
        if (mode==ProfessionalMode) s=professionalText(s);
        if (mode==PromptMode) {
            NSString *direct=substitute(s,@"^(?:(?:please +)?(?:can|could|would) you (?:please )?|please +)(?=[a-z])",@"");
            if (![direct isEqual:s] && [direct hasSuffix:@"?"]) direct=[direct substringToIndex:direct.length-1];
            s=promptSections(direct);
        }
        if (mode==NotesMode) s=substitute(s,@"[ ,;.]+next item[, ]+",@"\n");
        for (NSString *piece in [s componentsSeparatedByString:@"\n"]) {
            if (!piece.length) continue;
            NSString *item=finalPunctuation(piece,mode);
            if ((mode==CasualMode || mode==NotesMode) && item.length>1 && [item hasSuffix:@"."] &&
                ![item hasSuffix:@".."] && ![item rangeOfString:@"(?:[A-Za-z]\\.){2,}$" options:NSRegularExpressionSearch].length)
                item=[item substringToIndex:item.length-1];
            if (mode==NotesMode) item=[@"• " stringByAppendingString:item];
            [result addObject:item];
        }
    }
    NSString *out=[result componentsJoinedByString:@"\n"];
    return out.length ? out : text;
}
static BOOL validTemplate(NSString *format) {
    return [format isKindOfClass:NSString.class] && [format componentsSeparatedByString:@"{text}"].count==2;
}
// A missing order is the pre-editor pipeline. Keep unknown IDs inert and
// append newly available steps once, without rewriting stored workflows.
static NSArray *defaultSteps(void) {
    return @[@"apple",@"dictionary",@"rules",@"style",@"template",@"typescript"];
}
static NSArray *orderedSteps(NSDictionary *flow) {
    NSArray *known=defaultSteps();
    NSMutableOrderedSet *order=[NSMutableOrderedSet orderedSet];
    if ([flow[@"steps"] isKindOfClass:NSArray.class])
        for (id key in flow[@"steps"]) if ([known containsObject:key]) [order addObject:key];
    [order addObjectsFromArray:known];
    return order.array;
}
static BOOL stepEnabled(NSDictionary *flow,NSString *key) {
    if ([key isEqual:@"typescript"] && ![flow[@"scriptEnabled"] boolValue]) return NO;
    id disabled=flow[@"disabledSteps"];
    return ![disabled isKindOfClass:NSArray.class] || ![disabled containsObject:key];
}

enum { WorkflowDone=1, RewriteApplied=2, RewriteSkipped=4,
       ScriptApplied=8, ScriptUnavailable=16, ScriptFailed=32, ScriptTimeout=64 };
#if defined(VOXA_MODEL) || defined(VOXA_TEST_SCRIPT)
extern int run_typescript(const char *,const char *,unsigned char *,size_t);
#endif

// Only the background job supplies a report. Synchronous fallback paths
// can apply local rules but never invoke an external or generative step.
static NSString *applySteps(NSString *text,NSInteger mode,NSDictionary *flow,BOOL technical,int *report) {
    if (mode==LiteralMode) return rewrite(text,combinedRules(prefs(),mode),nil);
    NSString *out=text;
    for (NSString *step in orderedSteps(flow)) {
        if (!stepEnabled(flow,step)) continue;
        if ([step isEqual:@"apple"] && !technical && report && [flow[@"instructions"] length]) {
            *report|=RewriteSkipped;
        } else if ([step isEqual:@"typescript"] && report) {
            NSString *source=flow[@"script"];
            int count=-1;
            NSMutableData *bytes=[NSMutableData dataWithLength:65536];
#if defined(VOXA_MODEL) || defined(VOXA_TEST_SCRIPT)
            if ([source isKindOfClass:NSString.class] && source.length &&
                strlen(source.UTF8String)==[source lengthOfBytesUsingEncoding:NSUTF8StringEncoding])
                count=run_typescript(source.UTF8String,out.UTF8String,bytes.mutableBytes,bytes.length);
            else count=-2;
#endif
            NSString *result=count>0 && count<=(int)bytes.length ?
                [[NSString alloc] initWithBytes:bytes.bytes length:count encoding:NSUTF8StringEncoding] : nil;
            if (result.length) {
                out=result;
                *report|=ScriptApplied;
            } else {
                *report|=count==-1 ? ScriptUnavailable : count==-3 ? ScriptTimeout : ScriptFailed;
            }
        } else if ([step isEqual:@"dictionary"]) {
            out=rewrite(out,combinedRules(prefs(),mode),nil);
        } else if ([step isEqual:@"rules"]) {
            NSInteger line;
            out=rewrite(out,parseRules(flow[@"rules"],NO,&line),nil);
        } else if ([step isEqual:@"style"]) {
            out=styledText(out,mode);
        } else if ([step isEqual:@"template"] && validTemplate(flow[@"format"])) {
            out=[flow[@"format"] stringByReplacingOccurrencesOfString:@"{text}" withString:out];
        }
    }
    return out;
}
static NSString *completeOutput(NSString *text,NSInteger mode,NSDictionary *flow) {
    return applySteps(text,mode,flow,YES,NULL);
}

// Work on a snapshot. The worker must never read the live editors or the
// current destination while a second preview or dictation is being prepared.
char *run_workflow(const char *input,const char *json,bool technical,int *report) {
    @autoreleasepool {
        NSData *data=[NSData dataWithBytes:json length:strlen(json)];
        NSDictionary *flow=[NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
        if (![flow isKindOfClass:NSDictionary.class]) return NULL;
        NSInteger mode=[flow[@"base"] integerValue];
        NSString *out=applySteps(@(input),mode,flow,technical,report);
        if (!out.length) return NULL;
        *report|=WorkflowDone;
        return strdup(out.UTF8String);
    }
}
