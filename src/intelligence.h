// Session state is owned by the main thread. Only the optional language model
// runs on the transcription worker.
enum { CleanMode, LiteralMode, DeveloperMode, CasualMode, ProfessionalMode, NotesMode, PromptMode };
static NSInteger sessionMode;
static NSString *editSource;
static NSValue *editRange;
static bool stillFocused(void);

static NSString *substitute(NSString *text, NSString *pattern, NSString *replacement) {
    NSRegularExpression *regex = [NSRegularExpression regularExpressionWithPattern:pattern
        options:NSRegularExpressionCaseInsensitive error:NULL];
    return [regex stringByReplacingMatchesInString:text options:0 range:NSMakeRange(0,text.length)
        withTemplate:replacement];
}

static NSString *trimSpeech(NSString *text) {
    return [text stringByTrimmingCharactersInSet:
        [NSCharacterSet characterSetWithCharactersInString:@" .,!?;:\n\t"]];
}

static NSString *formatList(NSString *text) {
    // A separator ends before a fractional quantity such as ".5 liters".
    NSString *separator=@"(?:[: ]|[.,](?!\\d))+";
    NSString *body = substitute(text,[@"^(?:bullet (?:point|list)|numbered list|first(?:ly)?)"
        stringByAppendingString:separator],@"");
    if ([body isEqual:text]) return text;
    BOOL bullets = [text.lowercaseString hasPrefix:@"bullet"];
    if ([text.lowercaseString hasPrefix:@"first place "] &&
        [body.lowercaseString containsString:@" second place "]) return text;
    // Skip ordinals in noun phrases without suppressing later list markers.
    NSString *marker = bullets ? @"[.,; ]+\\b(?:bullet point|next item)" :
        @"[.,; ]+\\b(?:next item|(?<!\\b(?:a|the|my|our|your) )"
        "(?:second|third|fourth|fifth|sixth|seventh|eighth|ninth|tenth))";
    NSString *pattern=[marker stringByAppendingString:separator];
    NSArray *parts = [substitute(body,pattern,@"\n") componentsSeparatedByString:@"\n"];
    if (parts.count < 2) return text;
    NSMutableArray *lines = [NSMutableArray array];
    for (NSString *part in parts) {
        NSString *item = [part stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
        if (!item.length) return text;
        NSString *prefix = bullets ? @"• " : [NSString stringWithFormat:@"%lu. ",lines.count+1];
        [lines addObject:[prefix stringByAppendingString:item]];
    }
    return [lines componentsJoinedByString:@"\n"];
}

static NSString *cleanSpeech(NSString *text) {
    NSString *out = substitute(text,@"^(?:(?:um+|uh+|erm+|uhm+)[.!?] +)+",@"");
    out = substitute(out,@"(?:^|[ ,]+)(?:(?:um+|uh+|erm+|uhm+)\\b[, ]*)+",@" ");

    out = substitute(out,@" +([!?]|[.,](?!\\d))",@"$1");
    out = [out stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (!trimSpeech(out).length) return @"";
    // Restart at the last cue in the opening sentence.
    out = substitute(out,@"^[^.!?]+[., ]+scratch that[., ]+(?=\\w|[.,]\\d)",@"");
    // An inline repair replaces one whole word or numeric token.
    out = substitute(out,@"(?<!\\w)(?:[+-]?(?:\\d+(?:[.,]\\d+)*|[.,]\\d+)|[\\p{L}\\d'-]+)"
        "(?:, +(?:no[, ]+)?(?:I mean|make that)| +no[, ]+I mean)(?: |,(?!\\d))+(?=\\w|[.,]\\d)",@"");
    return formatList(out);
}

static NSArray *developerRules(void) {
    static NSArray *rules;
    static dispatch_once_t once;
    dispatch_once(&once,^{
        NSInteger line;
        rules = parseRules(@"git hub => GitHub\ngithub => GitHub\njava script => JavaScript\nJavaScript\n"
            "type script => TypeScript\nTypeScript\nnode js => Node.js\nreact js => React.js\n"
            "post gres => Postgres\nPostgreSQL\nC plus plus => C++\nC sharp => C#\n"
            "a p i => API\nAPI\nJSON\nHTTP\nHTTPS\nSQL\nCSS\nHTML\nDocker\nKubernetes\n"
            "pull request => PR\nlocalhost\nXcode\nVS Code\nPython\nRust\nSwift",YES,&line);
    });
    return rules;
}

// Merge before matching so a replacement never triggers another rule.
static NSArray *combinedRules(NSUserDefaults *store, NSInteger mode) {
    NSInteger line;
    NSMutableArray *rules = [NSMutableArray array];
    NSMutableSet *seen = [NSMutableSet set];
    for (NSArray *source in @[parseRules([store stringForKey:@"dictionary"],YES,&line) ?: @[],
            mode == LiteralMode ? @[] : (parseRules([store stringForKey:@"learned"],YES,&line) ?: @[]),
            mode == DeveloperMode ? developerRules() : @[]]) {
        for (NSArray *pair in source) {
            NSString *key = dictionaryKey(pair[0]);
            if (![seen containsObject:key]) [rules addObject:pair];
            [seen addObject:key];
        }
    }
    return [rules sortedArrayUsingComparator:^NSComparisonResult(NSArray *a, NSArray *b) {
        return [@([b[0] length]) compare:@([a[0] length])];
    }];
}

static NSArray *commandParts(NSString *text, NSString *separator) {
    NSRange split = [text rangeOfString:separator options:NSCaseInsensitiveSearch];
    if (!split.length) return nil;
    NSString *right = [text substringFromIndex:NSMaxRange(split)];
    if ([right rangeOfString:separator options:NSCaseInsensitiveSearch].length) return nil;
    NSString *left = [text substringToIndex:split.location];
    // The whole command already had sentence punctuation removed. Keep
    // literal punctuation in operands such as .NET and .env.
    NSCharacterSet *space = NSCharacterSet.whitespaceAndNewlineCharacterSet;
    return @[[left stringByTrimmingCharactersInSet:space],
             [right stringByTrimmingCharactersInSet:space]];
}

static BOOL learnSpelling(NSUserDefaults *store, NSString *command) {
    NSArray *parts = commandParts(command,@" as ");
    if (parts.count != 2 || command.length > 120 || [command containsString:@"=>"] ||
        [command rangeOfCharacterFromSet:NSCharacterSet.newlineCharacterSet].length) return NO;
    NSString *key = parts[0], *value = parts[1];
    // Ignore a dictation pause before "as" while preserving leading dots.
    key=substitute(key,@"[ .,!?;:]+$",@"");
    if (!trimSpeech(key).length || !trimSpeech(value).length) return NO;
    if ([value rangeOfString:@"^(?:\\p{L}\\p{M}*[ -])+\\p{L}\\p{M}*$" options:NSRegularExpressionSearch].length)
        value = [substitute(value,@"[ -]",@"") capitalizedString];
    NSInteger line;
    NSMutableArray *rows = [NSMutableArray arrayWithObject:[NSString stringWithFormat:@"%@ => %@",key,value]];
    for (NSArray *pair in parseRules([store stringForKey:@"learned"],YES,&line)) {
        if ([key caseInsensitiveCompare:pair[0]] != NSOrderedSame)
            [rows addObject:[NSString stringWithFormat:@"%@ => %@",pair[0],pair[1]]];
    }
    [store setObject:[rows componentsJoinedByString:@"\n"] forKey:@"learned"];
    return YES;
}

static NSValue *selectedRange(void) {
    if (!field || !AXIsProcessTrusted() || !stillFocused() || protectedInput()) return nil;
    CFTypeRef position = NULL;
    AXUIElementCopyAttributeValue(field,kAXSelectedTextRangeAttribute,&position);
    CFRange r;
    BOOL valid = position && CFGetTypeID(position)==AXValueGetTypeID() &&
        AXValueGetValue(position,kAXValueCFRangeType,&r) && r.location>=0 && r.length>0 &&
        r.length<=10000;
    if (position) CFRelease(position);
    return valid ? [NSValue valueWithRange:NSMakeRange(r.location,r.length)] : nil;
}

static NSString *selection(void) {
    if (!editRange || ![selectedRange() isEqual:editRange]) return nil;
    CFTypeRef raw = NULL;
    AXUIElementCopyAttributeValue(field,kAXSelectedTextAttribute,&raw);
    NSString *text = CFBridgingRelease(raw);
    return [text isKindOfClass:NSString.class] && text.length==editRange.rangeValue.length ? text : nil;
}

static BOOL sameSelection(void) {
    if (!editSource) return YES;
    return [selection() isEqual:editSource];
}

static BOOL editCommand(NSString *cmd) {
    return [@[@"uppercase",@"lowercase",@"title case",@"sentence case",@"bullet list",@"numbered list",
              @"remove bullets",@"wrap in quotes",@"wrap in parentheses",@"wrap in backticks",
              @"snake case",@"camel case",@"kebab case",@"clean up",@"fix punctuation"] containsObject:cmd] ||
        [cmd hasPrefix:@"replace "] || [cmd hasPrefix:@"prepend "] || [cmd hasPrefix:@"append "] ||
        [cmd hasPrefix:@"remove word "] || [cmd hasPrefix:@"insert "];
}

static NSString *finalPunctuation(NSString *text, NSInteger mode);
static NSString *advancedEdit(NSString *command, NSString *source) {
    NSString *cmd=command.lowercaseString;
    if ([cmd isEqual:@"wrap in quotes"]) return [NSString stringWithFormat:@"“%@”",source];
    if ([cmd isEqual:@"wrap in parentheses"]) return [NSString stringWithFormat:@"(%@)",source];
    if ([cmd isEqual:@"wrap in backticks"]) return [NSString stringWithFormat:@"`%@`",source];
    if ([cmd isEqual:@"sentence case"]) return finalPunctuation(source.lowercaseString,CleanMode);
    if ([cmd isEqual:@"fix punctuation"]) return finalPunctuation(source,CleanMode);
    if ([cmd isEqual:@"clean up"]) return finalPunctuation(cleanSpeech(source),CleanMode);
    if ([cmd hasPrefix:@"append "]) return [source stringByAppendingFormat:@" %@",[command substringFromIndex:7]];
    if ([cmd hasPrefix:@"prepend "]) return [NSString stringWithFormat:@"%@ %@",[command substringFromIndex:8],source];
    if ([cmd hasPrefix:@"remove word "]) {
        NSString *target=[NSRegularExpression escapedPatternForString:[command substringFromIndex:12]];
        NSString *pattern=[NSString stringWithFormat:@"(?<!\\w)%@(?!\\w) *",target];
        return [substitute(source,pattern,@"") stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
    }
    if ([cmd hasPrefix:@"insert "]) {
        for (NSString *separator in @[@" before ",@" after "]) {
            NSArray *parts=commandParts([command substringFromIndex:7],separator);
            if (![parts[0] length] || ![parts[1] length]) continue;
            NSRange r=[source rangeOfString:parts[1] options:NSCaseInsensitiveSearch];
            if (r.length) {
                NSMutableString *result=source.mutableCopy;
                if ([separator isEqual:@" before "]) [result insertString:[parts[0] stringByAppendingString:@" "] atIndex:r.location];
                else [result insertString:[@" " stringByAppendingString:parts[0]] atIndex:NSMaxRange(r)];
                return result;
            }
        }
    }
    if ([@[@"snake case",@"camel case",@"kebab case"] containsObject:cmd]) {
        NSMutableArray *words=[NSMutableArray array];
        // Keep existing camel-case boundaries when converting or reapplying a style.
        NSString *split=substitute(source,@"(?-i)(?<=[\\p{Ll}\\d])(?=\\p{Lu})",@" ");
        for (NSString *w in [split componentsSeparatedByCharactersInSet:NSCharacterSet.alphanumericCharacterSet.invertedSet]) {
            if (w.length) [words addObject:words.count && [cmd isEqual:@"camel case"] ? w.capitalizedString : w.lowercaseString];
        }
        return [words componentsJoinedByString:[cmd isEqual:@"snake case"] ? @"_" : [cmd isEqual:@"kebab case"] ? @"-" : @""];
    }
    if ([@[@"bullet list",@"numbered list",@"remove bullets"] containsObject:cmd]) {
        NSMutableArray *lines=[NSMutableArray array];
        BOOL remove=[cmd isEqual:@"remove bullets"];
        // In single-line lists, keep numeric separators such as $1,200 intact.
        NSString *items=remove || [source containsString:@"\n"] ? source :
            substitute(source,@"(?<!\\d),|,(?!\\d)",@"\n");
        for (NSString *line in [items componentsSeparatedByString:@"\n"]) {
            NSString *clean=substitute([line stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet],
                @"^(?:[-•*]|\\d+[.)])\\h+",@"");
            if (!clean.length) continue;
            NSString *prefix=remove ? @"" : [cmd isEqual:@"bullet list"] ? @"• " :
                [NSString stringWithFormat:@"%lu. ",lines.count+1];
            [lines addObject:[prefix stringByAppendingString:clean]];
        }
        return [lines componentsJoinedByString:@"\n"];
    }
    return nil;
}

static NSString *editSelection(NSString *command, NSString *source) {
    if ([command.lowercaseString isEqual:@"uppercase"]) return source.uppercaseString;
    if ([command.lowercaseString isEqual:@"lowercase"]) return source.lowercaseString;
    if ([command.lowercaseString isEqual:@"title case"]) return source.capitalizedString;
    if ([command.lowercaseString hasPrefix:@"replace "]) {
        NSArray *parts = commandParts([command substringFromIndex:8],@" with ");
        if (parts.count==2 && [parts[0] length] && [parts[1] length])
            return [source stringByReplacingOccurrencesOfString:parts[0]
                withString:parts[1] options:NSCaseInsensitiveSearch range:NSMakeRange(0,source.length)];
    }
    return advancedEdit(command,source);
}

// Skip prose formatting for standalone identifiers, addresses and commands.
// Embedded technical words are preserved by the model decoder.
static BOOL isTechnicalInput(NSString *text, NSInteger mode) {
    if ([text containsString:@"\n"] || [text containsString:@"`"]) return YES;
    if ([text rangeOfString:@"^(?:[#₹$£€]\\S+|[\\d.,+() /:-]+|\\S*[@_/=]\\S*|\\S+\\.\\w+|--?\\S+|\\w*[a-z][A-Z]\\w*)$"
        options:NSRegularExpressionSearch].length) return YES;
    if (mode==DeveloperMode && (![text containsString:@" "] ||
        [text rangeOfString:@"^(?:git(?! +hub\\b)|npm|npx|pnpm|yarn|bun|cargo|pip|python3?|docker|kubectl|brew|sudo|curl|cd|ls|mkdir|ssh|node|go|swift)\\s"
        options:NSRegularExpressionSearch|NSCaseInsensitiveSearch].length)) return YES;
    return NO;
}

static NSString *finalPunctuation(NSString *text, NSInteger mode) {
    if (mode==LiteralMode || !text.length || isTechnicalInput(text,mode)) return text;
    NSString *out = substitute(text,@" +([!?;:]|[.,](?!\\d))",@"$1");
    out = substitute(out,@"^(yes|no|yeah|okay|ok|well) +(?=(?:i|we|you|he|she|it|they|that|this)\\b)",@"$1, ");
    out = substitute(out,@"(?<![\\w@./-])i(?![\\w@/-]|\\.\\w)",@"I");
    // Capitalize only ordinary words. Leave e.g. iPhone and useState alone.
    NSRegularExpression *starts = [NSRegularExpression regularExpressionWithPattern:
        @"(?:^|[.!?] +)([a-z])(?=[a-z'’]*(?:\\s|[.,!?;:]?(?:\\s|$)))" options:0 error:NULL];
    NSMutableString *result = out.mutableCopy;
    for (NSTextCheckingResult *match in [starts matchesInString:out options:0 range:NSMakeRange(0,out.length)]) {
        NSRange r = [match rangeAtIndex:1];
        [result replaceCharactersInRange:r withString:[out substringWithRange:r].uppercaseString];
    }
    // Correct an ASR period only for clear direct questions, never an embedded
    // clause such as “I wonder where it is”.
    NSString *question = @"(?:^|[.!?] +)(?:(?:hey|hi|hello)(?: +\\w+)?,? +)?"
        "(?:(?:how|where|why|when|what|who|which)(?: +(?:many|much|long|far|time|often))? +"
        "(?:am|is|are|was|were|do|does|did|can|could|will|would|should|has|have)\\b|"
        "(?:can|could|will|would|should|do|did|have|are|were) +(?:i|you|we|they)\\b|"
        "(?:is|was|does|has) +(?:it|this|that|he|she|there)\\b|what['’]s\\b)"
        "(?:[^.!?]|\\.(?=\\d))*[\\p{L}\\p{N}]\\.?$";
    if ([result rangeOfString:question options:NSRegularExpressionSearch|NSCaseInsensitiveSearch].length) {
        if ([result hasSuffix:@"."]) [result deleteCharactersInRange:NSMakeRange(result.length-1,1)];
        [result appendString:@"?"];
    } else if ([result rangeOfString:@"[\\p{L}\\p{N}]$" options:NSRegularExpressionSearch].length &&
               ![result rangeOfString:@"(?:^| )\\S*[@/]\\S*$" options:NSRegularExpressionSearch].length) {
        [result appendString:@"."];
    }
    return result;
}
