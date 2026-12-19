// Output preferences and a side-effect-free text preview.
static NSView *outputTabs[3];
static NSSegmentedControl *outputNav;
static NSPopUpButton *testMode,*workflow,*basePicker,*siteList,*siteChoice;
static NSTextField *flowName,*flowNote,*siteName,*siteNote,*testNote,*modeHint;
static NSTextView *sampleInput,*sampleResult,*instructions,*localRules,*layout;
static NSButton *runButton,*removeFlow;
static NSInteger previewMode;
static NSDictionary *previewFlow;
static NSMutableArray *editingSteps;
static NSMutableSet *disabledSteps;
static NSView *stepPanel;
static NSString *scriptDraft;
static BOOL scriptAllowed;
static NSButton *scriptButton;

static void drawSteps(void) {
    NSDictionary *titles=@{@"apple":@"Apple Intelligence instructions",@"dictionary":@"Dictionary",
        @"rules":@"Workflow replacements",@"style":@"Base style",@"template":@"Template",@"typescript":@"TypeScript"};
    for (NSView *child in stepPanel.subviews.copy) [child removeFromSuperview];
    for (NSInteger i=0;i<(NSInteger)editingSteps.count;i++) {
        NSString *key=editingSteps[i];
        CGFloat y=i*40;
        NSButton *toggle=[NSButton checkboxWithTitle:titles[key] target:controller action:@selector(toggleStep:)];
        toggle.identifier=key;
        if ([key isEqual:@"typescript"] && !scriptAllowed) {
            toggle.enabled=NO;
            toggle.toolTip=@"Open TypeScript in the workflow editor to enable a trusted script.";
        }
        toggle.state=[disabledSteps containsObject:key] ? NSControlStateValueOff : NSControlStateValueOn;
        toggle.frame=NSMakeRect(0,y+6,262,22);
        [stepPanel addSubview:toggle];
        for (NSInteger delta=-1;delta<=1;delta+=2) {
            NSButton *button=[NSButton buttonWithTitle:delta<0 ? @"↑" : @"↓" target:controller action:@selector(moveStep:)];
            button.identifier=key;
            button.tag=delta;
            button.enabled=i+delta>=0 && i+delta<(NSInteger)editingSteps.count;
            button.frame=NSMakeRect(delta<0 ? 268 : 310,y,42,32);
            button.toolTip=[NSString stringWithFormat:@"Move %@ %@",titles[key],delta<0 ? @"up" : @"down"];
            [stepPanel addSubview:button];
        }
    }
}

static void fillModes(NSPopUpButton *picker,id choice,BOOL inherit) {
    [picker removeAllItems];
    for (NSString *name in modeNames()) {
        [picker addItemWithTitle:name];
        picker.lastItem.representedObject=@(picker.numberOfItems-1);
    }
    NSDictionary *flows=[prefs() dictionaryForKey:@"workflows"];
    for (NSString *key in [flows.allKeys sortedArrayUsingSelector:@selector(compare:)]) {
        [picker addItemWithTitle:[@"Workflow · " stringByAppendingString:flows[key][@"name"]]];
        picker.lastItem.representedObject=key;
    }
    if (inherit) [picker addItemWithTitle:@"Use default"];
    NSInteger index=choice ? [picker indexOfItemWithRepresentedObject:choice] : -1;
    [picker selectItemAtIndex:index>=0 ? index : inherit ? picker.numberOfItems-1 : 0];
}
static NSPopUpButton *outputPicker(NSView *v,CGFloat x,CGFloat y,CGFloat w,SEL action) {
    NSPopUpButton *p=[[NSPopUpButton alloc] initWithFrame:NSMakeRect(x-2,y,w+4,30) pullsDown:NO];
    p.target=controller;
    p.action=action;
    [v addSubview:p];
    return p;
}
static NSTextField *outputField(NSView *v,CGFloat y,CGFloat w,NSString *placeholder) {
    NSTextField *f=[[NSTextField alloc] initWithFrame:NSMakeRect(0,y,w,27)];
    f.placeholderString=placeholder;
    f.font=[NSFont systemFontOfSize:14];
    [v addSubview:f];
    return f;
}
static NSTextView *outputEditor(NSView *v,CGFloat y,CGFloat height) {
    NSScrollView *scroll=[NSTextView scrollableTextView];
    scroll.frame=NSMakeRect(0,y,540,height);
    scroll.wantsLayer=YES;
    scroll.layer.cornerRadius=9;
    scroll.layer.borderWidth=1;
    scroll.layer.borderColor=ink(0xc8c9bf).CGColor;
    NSTextView *t=scroll.documentView;
    t.richText=NO;
    t.backgroundColor=ink(Surface);
    scroll.backgroundColor=ink(Surface);
    t.automaticQuoteSubstitutionEnabled=NO;
    t.automaticDashSubstitutionEnabled=NO;
    t.automaticTextReplacementEnabled=NO;
    t.automaticSpellingCorrectionEnabled=NO;
    t.font=[NSFont systemFontOfSize:14];
    t.textContainerInset=NSMakeSize(7,7);
    [v addSubview:scroll];
    return t;
}
static void describeMode(void) {
    id choice=testMode.selectedItem.representedObject;
    NSArray *hints=@[@"Standard punctuation and local cleanup.",@"Keep spoken wording and apply the manual dictionary.",
        @"Recognize technical terms and preserve commands.",@"Drop the final period for chat messages.",
        @"Expand common contractions and use a formal greeting.",@"Say “next item” between bullet points.",
        @"Try “please create … context … constraints … output format …”."];
    modeHint.stringValue=hints[baseMode(prefs(),choice)];
}
static void showFlow(void) {
    NSDictionary *flow=flowFor(prefs(),workflow.selectedItem.representedObject);
    scriptDraft=flow[@"script"] ?: @"";
    scriptAllowed=[flow[@"scriptEnabled"] boolValue];
    scriptButton.title=scriptAllowed ? @"TypeScript ✓" : @"TypeScript…";
    editingSteps=orderedSteps(flow).mutableCopy;
    disabledSteps=[NSMutableSet set];
    for (NSString *key in editingSteps) if (!stepEnabled(flow,key)) [disabledSteps addObject:key];
    flowName.stringValue=flow[@"name"] ?: @"";
    [basePicker selectItemAtIndex:[basePicker indexOfItemWithRepresentedObject:flow[@"base"] ?: @0]];
    instructions.string=flow[@"instructions"] ?: @"";
    localRules.string=flow[@"rules"] ?: @"";
    layout.string=flow[@"format"] ?: @"{text}";
    removeFlow.enabled=flow!=nil;
    flowNote.stringValue=@"Assign saved workflows in Dictation or Websites.";
}
static void showSite(void) {
    NSString *host=siteList.selectedItem.representedObject;
    siteName.stringValue=host ?: @"";
    fillModes(siteChoice,host ? [prefs() dictionaryForKey:@"siteModes"][host] : @0,NO);
    siteNote.stringValue=@"";
}
static void loadSites(void) {
    [siteList removeAllItems];
    [siteList addItemWithTitle:@"New website"];
    for (NSString *host in [[[prefs() dictionaryForKey:@"siteModes"] allKeys] sortedArrayUsingSelector:@selector(compare:)]) {
        [siteList addItemWithTitle:host];
        siteList.lastItem.representedObject=host;
    }
}
static void reloadOutput(void) {
    fillModes(testMode,testMode.selectedItem.representedObject,NO);
    describeMode();
    [workflow removeAllItems];
    [workflow addItemWithTitle:@"New workflow"];
    NSDictionary *flows=[prefs() dictionaryForKey:@"workflows"];
    for (NSString *key in [flows.allKeys sortedArrayUsingSelector:@selector(compare:)]) {
        [workflow addItemWithTitle:[@"Edit · " stringByAppendingString:flows[key][@"name"]]];
        workflow.lastItem.representedObject=key;
    }
    loadSites();
    showFlow();
    showSite();
}
#if defined(VOXA_MODEL) || defined(VOXA_TEST_PREVIEW)
extern bool preview_output(const char *,const char *,int);
#else
static bool preview_output(const char *text,const char *json,int stage) { return false; }
#endif
void output_preview_ready(const char *text,bool success,int report) {
    @autoreleasepool {
        NSString *s=[NSString stringWithUTF8String:text];
        dispatch_async(dispatch_get_main_queue(),^{
            sampleResult.string=(report & WorkflowDone) ? s : completeOutput(s,previewMode,previewFlow);
            testNote.stringValue=(report & ScriptTimeout) ? @"Script timed out. Kept input." :
                (report & ScriptUnavailable) ? @"Node 26+ unavailable. Kept input." :
                (report & ScriptFailed) ? @"Invalid script or result. Kept input." :
                (report & ScriptApplied) ? ((report & RewriteSkipped) ? @"Script applied. AI skipped." : @"TypeScript applied.") :
                (report & RewriteApplied) ? @"Apple Intelligence applied." :
                (report & RewriteSkipped) ? @"AI skipped. Showing local rules." :
                success ? @"Hex cleanup applied." : @"Using local rules.";
            runButton.enabled=YES;
            testMode.enabled=YES;
            sampleInput.editable=YES;
        });
    }
}
@implementation VoxaController (Output)
- (void)outputTab:(NSSegmentedControl *)sender {
    for (int i=0;i<3;i++) outputTabs[i].hidden=i!=sender.selectedSegment;
}
- (void)testChoice:(id)sender { describeMode(); sampleResult.string=@""; testNote.stringValue=@""; }
- (void)tryOutput:(id)sender {
    if (!runButton.enabled) return;
    sampleResult.string=@"";
    NSString *s=sampleInput.string;
    if (!s.length || s.length>4000) {testNote.stringValue=@"Enter 1–4,000 characters.";return;}
    id choice=testMode.selectedItem.representedObject;
    previewFlow=flowFor(prefs(),choice);
    previewMode=baseMode(prefs(),choice);
    NSInteger line;
    NSString *snippet=expandSnippet(s,parseRules([prefs() stringForKey:@"snippets"],NO,&line));
    if (snippet) { sampleResult.string=snippet; testNote.stringValue=@"Exact snippet."; return; }
    int stage;
    NSString *prepared=prepareOutput(s,previewMode,NO,&stage);
    if (!prepared) { testNote.stringValue=@"Only filler words found."; return; }
    if (stage==ApplyRules && previewFlow && previewMode!=LiteralMode) stage=WorkflowOnly;
    if (stage==ApplyRules) {
        sampleResult.string=completeOutput(prepared,previewMode,previewFlow);
        testNote.stringValue=@"No model needed.";
        return;
    }
    if (sessionBusy || meetingBusy || importBusy || !preview_output(prepared.UTF8String,optionsJSON(previewMode,previewFlow,YES).UTF8String,stage)) {
        testNote.stringValue=@"Busy. Try again shortly.";
        return;
    }
    testNote.stringValue=@"Processing locally…";
    runButton.enabled=NO;
    testMode.enabled=NO;
    sampleInput.editable=NO;
}
- (void)editScript:(id)sender {
    NSAlert *alert=[NSAlert new];
    alert.messageText=@"TypeScript transform";
    alert.informativeText=@"Only enable code you trust. It receives this step’s text during dictation and Test output. Voxa grants no file, network or process access. Requires local Node 26+.";
    NSView *panel=[[VoxaPage alloc] initWithFrame:NSMakeRect(0,0,540,254)];
    NSButton *allow=[NSButton checkboxWithTitle:@"Enable this script for this workflow" target:nil action:NULL];
    allow.state=scriptAllowed ? NSControlStateValueOn : NSControlStateValueOff;
    allow.frame=NSMakeRect(0,0,520,24);
    [panel addSubview:allow];
    NSTextView *editor=outputEditor(panel,34,166);
    editor.font=[NSFont monospacedSystemFontOfSize:13 weight:NSFontWeightRegular];
    editor.string=scriptDraft.length ? scriptDraft : @"function transform(text: string): string {\n  return text.trim();\n}";
    NSTextField *hint=label(panel,0,212,540,13,@"Return text within 150 ms. On failure the next step gets the original input.",Secondary,NO);
    alert.accessoryView=panel;
    [alert addButtonWithTitle:@"Apply"];
    [alert addButtonWithTitle:@"Cancel"];
    while ([alert runModal]==NSAlertFirstButtonReturn) {
        BOOL enabled=allow.state==NSControlStateValueOn;
        NSString *source=editor.string;
        if ([source lengthOfBytesUsingEncoding:NSUTF8StringEncoding]>8192 ||
            (enabled && ![source stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].length)) {
            hint.stringValue=@"Enter a script of up to 8 KiB before enabling it.";
            hint.textColor=ink(Destructive);
            continue;
        }
        scriptDraft=source.copy;
        if (enabled && !scriptAllowed) [disabledSteps removeObject:@"typescript"];
        if (!enabled) [disabledSteps addObject:@"typescript"];
        scriptAllowed=enabled;
        scriptButton.title=enabled ? @"TypeScript ✓" : @"TypeScript…";
        flowNote.stringValue=@"Save this workflow, then try it in Test output.";
        break;
    }
}
- (void)toggleStep:(NSButton *)button {
    if (button.state==NSControlStateValueOn) [disabledSteps removeObject:button.identifier];
    else [disabledSteps addObject:button.identifier];
}
- (void)moveStep:(NSButton *)button {
    NSInteger i=[editingSteps indexOfObject:button.identifier];
    if (i==NSNotFound || !button.enabled) return;
    [editingSteps exchangeObjectAtIndex:i withObjectAtIndex:i+button.tag];
    drawSteps();
}
- (void)editSteps:(id)sender {
    NSAlert *alert=[NSAlert new];
    alert.messageText=@"Output steps";
    alert.informativeText=@"Steps run from top to bottom after speech cleanup. Uncheck a step to skip it. Save the workflow to keep your changes.";
    NSArray *previous=editingSteps.copy;
    NSSet *disabled=disabledSteps.copy;
    stepPanel=[[VoxaPage alloc] initWithFrame:NSMakeRect(0,0,360,editingSteps.count*40)];
    drawSteps();
    alert.accessoryView=stepPanel;
    [alert addButtonWithTitle:@"Done"];
    [alert addButtonWithTitle:@"Cancel"];
    if ([alert runModal]!=NSAlertFirstButtonReturn) {
        editingSteps=previous.mutableCopy;
        disabledSteps=disabled.mutableCopy;
    } else flowNote.stringValue=@"Steps updated. Save the workflow to apply them.";
    stepPanel=nil;
}
- (void)flowSelected:(id)sender { showFlow(); }
- (void)saveFlow:(id)sender {
    NSString *name=[flowName.stringValue stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    NSString *key=workflow.selectedItem.representedObject ?: NSUUID.UUID.UUIDString;
    NSMutableDictionary *flows=[[prefs() dictionaryForKey:@"workflows"] mutableCopy] ?: [NSMutableDictionary dictionary];
    if (!runButton.enabled) {flowNote.stringValue=@"Wait for the output test to finish.";return;}
    if (!name.length || name.length>40) {flowNote.stringValue=@"Enter a name up to 40 characters.";return;}
    for (NSString *other in flows) if (![key isEqual:other] && [flows[other][@"name"] caseInsensitiveCompare:name]==NSOrderedSame) {
        flowNote.stringValue=@"Choose a unique name.";return;
    }
    NSInteger line;
    if (!parseRules(localRules.string,NO,&line)) {flowNote.stringValue=[NSString stringWithFormat:@"Check replacement on line %ld.",line];return;}
    if (!validTemplate(layout.string)) {flowNote.stringValue=@"Include {text} exactly once.";return;}
    if (instructions.string.length>600 || localRules.string.length>4000 || layout.string.length>1000) {
        flowNote.stringValue=@"Limit AI to 600, rules to 4,000 and layout to 1,000.";return;
    }
    flows[key]=@{@"script":scriptDraft ?: @"",@"scriptEnabled":@(scriptAllowed),@"steps":editingSteps.copy,@"disabledSteps":disabledSteps.allObjects,@"name":name,@"base":basePicker.selectedItem.representedObject,@"rules":localRules.string,
        @"instructions":[instructions.string stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet],@"format":layout.string};
    [prefs() setObject:flows forKey:@"workflows"];
    reloadOutput();
    [workflow selectItemAtIndex:[workflow indexOfItemWithRepresentedObject:key]];
    showFlow();
    [testMode selectItemAtIndex:[testMode indexOfItemWithRepresentedObject:key]];
    [self testChoice:nil];
    flowNote.stringValue=@"Saved. Open Test output to try it.";
}
- (void)deleteFlow:(id)sender {
    NSString *key=workflow.selectedItem.representedObject;
    if (!key || !runButton.enabled) return;
    NSAlert *alert=[NSAlert new];
    alert.messageText=@"Delete this workflow?";
    alert.informativeText=@"Its app and website overrides will be removed. If it is the default, Clean will take its place.";
    [alert addButtonWithTitle:@"Cancel"]; [alert addButtonWithTitle:@"Delete"];
    if ([alert runModal]!=NSAlertSecondButtonReturn) return;
    for (NSString *group in @[@"appModes",@"siteModes"]) {
        NSMutableDictionary *map=[[prefs() dictionaryForKey:group] mutableCopy];
        [map removeObjectsForKeys:[map allKeysForObject:key]];
        if (map) [prefs() setObject:map forKey:group];
    }
    if ([[prefs() objectForKey:@"defaultMode"] isEqual:key]) [prefs() setInteger:0 forKey:@"defaultMode"];
    NSMutableDictionary *flows=[[prefs() dictionaryForKey:@"workflows"] mutableCopy];
    [flows removeObjectForKey:key];
    [prefs() setObject:flows forKey:@"workflows"];
    reloadOutput();
}
- (void)siteSelected:(id)sender { showSite(); }
- (void)changeSite:(NSButton *)sender {
    NSString *old=siteList.selectedItem.representedObject;
    NSString *host=sender.tag ? old : webHost(siteName.stringValue,YES);
    if (!host) {siteNote.stringValue=sender.tag ? @"Select a saved website first." : @"Enter a valid host such as docs.example.com.";return;}
    NSMutableDictionary *sites=[[prefs() dictionaryForKey:@"siteModes"] mutableCopy] ?: [NSMutableDictionary dictionary];
    if (!sender.tag && sites[host] && ![host isEqual:old]) {
        siteNote.stringValue=@"Select this website above to edit its existing rule.";return;
    }
    if (old) [sites removeObjectForKey:old];
    if (!sender.tag) sites[host]=siteChoice.selectedItem.representedObject;
    [prefs() setObject:sites forKey:@"siteModes"];
    loadSites();
    if (!sender.tag) [siteList selectItemWithTitle:host];
    showSite();
    siteNote.stringValue=sender.tag ? @"Website removed." : [@"Saved for " stringByAppendingString:host];
}
@end
static void buildOutput(NSView *page) {
    outputNav=[NSSegmentedControl segmentedControlWithLabels:@[@"Test output",@"Workflows",@"Websites"]
        trackingMode:NSSegmentSwitchTrackingSelectOne target:controller action:@selector(outputTab:)];
    outputNav.frame=NSMakeRect(-2,48,544,30);
    outputNav.selectedSegment=0;
    [page addSubview:outputNav];
    for (int i=0;i<3;i++) {
        outputTabs[i]=box(page,NSMakeRect(0,92,540,437),0,0);
        outputTabs[i].hidden=i!=0;
    }
    NSView *v=outputTabs[0];
    testMode=outputPicker(v,0,0,312,@selector(testChoice:));
    runButton=action(v,NSMakeRect(382,0,158,32),@"Test output",@selector(tryOutput:),0,Accent,White);
    modeHint=label(v,0,39,540,13,@"",Secondary,NO);
    label(v,0,75,540,15,@"Sample dictation",Primary,YES);
    sampleInput=outputEditor(v,104,92);
    sampleInput.string=@"hey I’m running late can you move the call to three";
    label(v,0,216,176,15,@"Result",Primary,YES);
    testNote=label(v,170,217,370,13,@"",Accent,NO);
    testNote.alignment=NSTextAlignmentRight;
    sampleResult=outputEditor(v,246,123);
    sampleResult.editable=NO;
    sampleResult.backgroundColor=ink(Sage);
    paragraph(v,0,386,540,@"Runs locally without editor context, voice actions or pasting. Samples stay out of history and replay.");

    v=outputTabs[1];
    workflow=outputPicker(v,0,0,230,@selector(flowSelected:));
    action(v,NSMakeRect(240,0,96,31),@"Steps…",@selector(editSteps:),0,Surface,Primary);
    removeFlow=action(v,NSMakeRect(347,0,83,31),@"Delete…",@selector(deleteFlow:),0,Surface,Destructive);
    action(v,NSMakeRect(441,0,99,31),@"Save",@selector(saveFlow:),0,Accent,White);
    flowName=outputField(v,48,326,@"Workflow name");
    basePicker=outputPicker(v,345,46,195,NULL);
    for (NSInteger mode=CleanMode;mode<=PromptMode;mode++) {
        if (mode==LiteralMode) continue;
        [basePicker addItemWithTitle:modeNames()[mode]];
        basePicker.lastItem.representedObject=@(mode);
    }
    label(v,0,91,390,14,@"Apple Intelligence instructions  ·  optional",Primary,YES);
    scriptButton=action(v,NSMakeRect(406,82,134,29),@"TypeScript…",@selector(editScript:),0,Surface,Primary);
    instructions=outputEditor(v,116,56);
    label(v,0,177,540,12,@"Generative AI rewrites are unavailable. Other workflow steps still run.",Secondary,NO);
    label(v,0,210,540,14,@"Replacements  ·  one per line, e.g. team => Design team",Primary,YES);
    localRules=outputEditor(v,236,61);
    label(v,0,312,540,14,@"Template  ·  place {text} where the dictation should go",Primary,YES);
    layout=outputEditor(v,338,59);
    flowNote=label(v,0,408,540,13,@"",Accent,NO);

    v=outputTabs[2];
    label(v,0,4,540,17,@"Website overrides",Primary,YES);
    paragraph(v,0,37,540,@"Choose a mode or saved workflow for an exact hostname. A website rule takes priority over the app and default modes.");
    siteList=outputPicker(v,0,98,540,@selector(siteSelected:));
    siteName=outputField(v,148,300,@"docs.example.com");
    siteChoice=outputPicker(v,312,146,228,NULL);
    action(v,NSMakeRect(0,197,139,34),@"Save website",@selector(changeSite:),0,Accent,White);
    action(v,NSMakeRect(151,197,112,34),@"Remove",@selector(changeSite:),1,Surface,Destructive);
    siteNote=label(v,0,245,540,13,@"",Accent,NO);
    NSView *info=box(v,NSMakeRect(0,286,540,129),Surface,12);
    label(info,16,13,505,15,@"Browser access",Primary,YES);
    paragraph(info,16,42,505,@"Saving a rule enables address checks via Accessibility in supported browsers. Only the hostname is saved. If the address is unavailable or Copy only is on, Voxa uses the app or default mode.");
    reloadOutput();
}
