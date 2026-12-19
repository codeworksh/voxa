// AppKit owns the main window and text editing. The recording HUD stays in GPUI.
typedef NS_ENUM(NSInteger, Section) { Home, Insights, Dictionary, Snippets, Shortcuts, Models, Dictation, RecordingPage, IntelligencePage, OutputPage, MeetingsPage, Settings, SectionCount };

static NSWindow *dashboard;
static NSView *pages[SectionCount];
static NSButton *navigation[SectionCount], *micButton, *axButton, *repair, *historySwitch, *copyButton;
static NSTextField *taggerLabel, *statusLabel, *deviceLabel, *accessLabel, *metric[4], *detail[4], *ruleNote[2];
static NSTextView *editors[2];
static NSSearchField *search;
static NSScrollView *feed;
static void showPage(Section section);
static void renderFeed(void);

static NSColor *ink(unsigned rgb) {
    return [NSColor colorWithSRGBRed:(rgb>>16)/255. green:((rgb>>8)&255)/255. blue:(rgb&255)/255. alpha:1];
}
enum {
    Primary=0x1d2c23, Secondary=0x62675b, Canvas=0xf5f2e9, Surface=0xf7f5ee,
    Line=0xe6e3d8, Accent=0x1d6044, Selected=0xdde9d7, White=0xffffff,
    Disabled=0x787c70, Warning=0x945122, Destructive=0xa13827,
    Forest=0x163c2b, Apricot=0xffb276, Sage=0xeaf0e2, Cream=0xfff3d3
};

@interface VoxaPage : NSView
@end
@implementation VoxaPage
- (BOOL)isFlipped { return YES; }
@end

// Five rounded strokes form the Voxa mark and the bands in the voice print.
@interface VoxaMark : VoxaPage
@end
@implementation VoxaMark
- (void)drawRect:(NSRect)rect {
    (void)rect;
    CGFloat top[]={3,9,15,9,3};
    for (int i=0;i<5;i++) {
        [ink(i==4 ? 0xe77034 : Forest) setFill];
        NSRect bar=NSMakeRect(1+7*i,top[i],5,17);
        [[NSBezierPath bezierPathWithRoundedRect:bar xRadius:2.5 yRadius:2.5] fill];
    }
}
@end

@interface VoxaPrint : VoxaPage
@end
@implementation VoxaPrint
- (void)drawRect:(NSRect)rect {
    (void)rect;
    CGFloat w=self.bounds.size.width;
    [[NSBezierPath bezierPathWithRoundedRect:self.bounds xRadius:16 yRadius:16] addClip];
    [ink(Forest) setFill];
    NSRectFill(self.bounds);
    // The print bleeds off the right edge while leaving the text column clear.
    CGFloat start=MAX(276,w*.46), span=w-start;
    unsigned colors[]={0xff804e,Apricot,Cream,0xc1dba4,0x77b58c};
    for (int band=0;band<5;band++) {
        NSBezierPath *wave=[NSBezierPath bezierPath];
        for (int x=0;x<=span+10;x++) {
            CGFloat t=x/span;
            CGFloat amplitude=1-exp(-26*t*t);
            CGFloat center=72+amplitude*(28*sin(10*t-1.3)+6*sin(20*t));
            CGFloat spread=8+amplitude*(3+1.5*sin(13*t));
            NSPoint point=NSMakePoint(start+x,center+(band-2)*spread);
            if (x==0) [wave moveToPoint:point];
            else [wave lineToPoint:point];
        }
        wave.lineCapStyle=NSLineCapStyleRound;
        wave.lineWidth=MIN(7,span/36);
        [ink(colors[band]) setStroke];
        [wave stroke];
    }
}
@end

static NSView *box(NSView *parent, NSRect frame, unsigned color, CGFloat radius) {
    VoxaPage *v = [[VoxaPage alloc] initWithFrame:frame];
    if (color) {
        v.wantsLayer = YES;
        v.layer.backgroundColor = ink(color).CGColor;
        v.layer.cornerRadius = radius;
    }
    [parent addSubview:v];
    return v;
}
static NSTextField *label(NSView *v, CGFloat x, CGFloat y, CGFloat width, CGFloat size,
                          NSString *text, unsigned color, BOOL bold) {
    NSTextField *l = [NSTextField labelWithString:text];
    l.frame = NSMakeRect(x,y,width,ceil(size*1.45));
    l.font = [NSFont systemFontOfSize:size weight:bold ? NSFontWeightSemibold : NSFontWeightRegular];
    l.textColor = ink(color);
    l.lineBreakMode = NSLineBreakByTruncatingTail;
    [v addSubview:l];
    return l;
}
static NSTextField *paragraph(NSView *v, CGFloat x, CGFloat y, CGFloat width, NSString *s) {
    NSTextField *l = [NSTextField wrappingLabelWithString:s];
    l.font = [NSFont systemFontOfSize:14];
    l.textColor = ink(Secondary);
    l.frame = NSMakeRect(x,y,width,ceil([l.cell cellSizeForBounds:NSMakeRect(0,0,width,10000)].height)+2);
    [v addSubview:l];
    return l;
}
static void symbol(NSView *v, NSString *name, CGFloat x, CGFloat y, CGFloat size, unsigned color) {
    NSImageView *icon = [NSImageView imageViewWithImage:[NSImage imageWithSystemSymbolName:name accessibilityDescription:nil]];
    icon.frame = NSMakeRect(x,y,size,size);
    icon.imageScaling = NSImageScaleProportionallyUpOrDown;
    icon.contentTintColor = ink(color);
    [v addSubview:icon];
}

@interface VoxaButton : NSButton
@property unsigned foreground;
@property unsigned fill;
@property(copy) NSString *symbolName;
@property BOOL hovering;
@end
@implementation VoxaButton
- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    for (NSTrackingArea *area in self.trackingAreas) if (area.owner==self) [self removeTrackingArea:area];
    [self addTrackingArea:[[NSTrackingArea alloc] initWithRect:NSZeroRect
        options:NSTrackingMouseEnteredAndExited|NSTrackingActiveInActiveApp|NSTrackingInVisibleRect
        owner:self userInfo:nil]];
}
- (void)mouseEntered:(NSEvent *)event { (void)event; self.hovering=YES; self.needsDisplay=YES; }
- (void)mouseExited:(NSEvent *)event { (void)event; self.hovering=NO; self.needsDisplay=YES; }
- (void)resetCursorRects { if (self.enabled) [self addCursorRect:self.bounds cursor:NSCursor.pointingHandCursor]; }
- (void)drawRect:(NSRect)rect {
    (void)rect;
    NSRect b=self.bounds;
    NSBezierPath *path=[NSBezierPath bezierPathWithRoundedRect:b xRadius:9 yRadius:9];
    if (_fill) { [ink(_fill) setFill]; [path fill]; }
    if (self.enabled && (_hovering || self.highlighted)) {
        [[ink(_foreground) colorWithAlphaComponent:self.highlighted ? .16 : .07] setFill];
        [path fill];
    }
    NSColor *fg=ink(self.enabled ? _foreground : Disabled);
    if (_symbolName) {
        NSImage *img=[NSImage imageWithSystemSymbolName:_symbolName accessibilityDescription:nil];
        CGFloat scale=17/MAX(img.size.width,img.size.height);
        NSSize sz=NSMakeSize(img.size.width*scale,img.size.height*scale);
        [img drawInRect:NSMakeRect(20-sz.width/2,NSMidY(b)-sz.height/2,sz.width,sz.height)
            fromRect:NSZeroRect operation:NSCompositingOperationSourceOver fraction:1 respectFlipped:YES hints:nil];
    }
    NSDictionary *attrs=@{NSFontAttributeName:[NSFont systemFontOfSize:_symbolName ? 14 : 13
        weight:NSFontWeightMedium],NSForegroundColorAttributeName:fg};
    NSSize sz=[self.title sizeWithAttributes:attrs];
    [self.title drawAtPoint:NSMakePoint(_symbolName ? 39 : round(NSMidX(b)-sz.width/2),
        round(NSMidY(b)-sz.height/2)) withAttributes:attrs];
}
@end

@interface VoxaController : NSObject <NSWindowDelegate,NSSearchFieldDelegate,NSTextViewDelegate>
@end
static VoxaController *controller;

static VoxaButton *action(NSView *v, NSRect frame, NSString *title, SEL selector, NSInteger tag,
                          unsigned fill, unsigned foreground) {
    VoxaButton *b=[[VoxaButton alloc] initWithFrame:frame];
    b.title=title;
    b.bordered=NO;
    b.target=controller;
    b.action=selector;
    b.tag=tag;
    b.fill=fill;
    b.foreground=foreground;
    [v addSubview:b];
    return b;
}
static NSButton *check(NSView *v, CGFloat y, NSString *title, NSString *key) {
    NSButton *b=[NSButton checkboxWithTitle:title target:controller action:@selector(toggle:)];
    b.identifier=key;
    b.state=[prefs() boolForKey:key];
    b.font=[NSFont systemFontOfSize:14];
    [b sizeToFit];
    [b setFrameOrigin:NSMakePoint(0,y)];
    [v addSubview:b];
    return b;
}
#include "recording.h"
static void updateStatus(void) {
    if (!statusLabel) return;
    int cleanup=atomic_load(&cleanupStatus);
    taggerLabel.stringValue = cleanup>0 ? @"Ready  ·  Local English cleanup" :
        cleanup<0 ? @"Using cleanup rules  ·  Verify & Reload to retry" : @"Waiting for speech model";
    taggerLabel.textColor=ink(cleanup<0 ? Warning : Accent);
    BOOL mic=mic_allowed(), ax=paste_allowed();
    BOOL copyOnly=[prefs() boolForKey:@"copyOnly"];
    AVAuthorizationStatus auth=[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
    permissionGuide.stringValue=auth==AVAuthorizationStatusNotDetermined ? @"Click Test input to request microphone access, then test again." :
        auth==AVAuthorizationStatusRestricted ? @"Microphone access is restricted by this Mac’s settings." :
        !mic ? @"Microphone blocked. Enable it in Settings, then run the check." :
        ax ? @"Microphone and Accessibility enabled." :
        copyOnly ? @"Microphone enabled. Copy only works without Accessibility." :
        @"Paste blocked. If already on, remove Voxa and add the current app.";
    testButton.enabled=!sessionBusy && !meetingBusy;
    BOOL ready=shortcutsReady && mic && (ax || copyOnly) && (modelStatus==1 || modelStatus==2);
    NSString *message=!shortcutsReady ? @"Shortcut conflict" :
        !modelStatus ? @"Preparing model" : modelStatus>2 ? @"Check model" :
        !mic ? @"Set up microphone" : copyOnly ? @"Copy only" : !ax ? @"Manual copy" : @"Ready";
    if (sessionBusy) message=state.title;
    if (importBusy) message=import_cancelled() ? @"Cancelling import" : @"Transcribing file";
    if (meetingBusy) message=meetingLive ? @"Recording meeting" : @"Processing meeting";
    statusLabel.stringValue=[@"●  " stringByAppendingString:message ?: @"Starting"];
    statusLabel.textColor=ink(ready ? Accent : Warning);
    statusLabel.toolTip=@"See Settings for microphone and Accessibility permissions, or Models for the active model.";
    micButton.title=mic ? @"Enabled" : @"Enable";
    micButton.enabled=!mic;
    axButton.title=ax ? @"Enabled" : @"Enable";
    axButton.enabled=!ax;
    repair.hidden=ax;
    accessLabel.stringValue=!mic ? @"Enable microphone" : copyOnly ? @"Copy only" : !ax ? @"Enable automatic paste" : @"Automatic paste enabled";
    deviceLabel.stringValue=inputs.title ?: @"System default";
    copyButton.enabled=copyLast.action != NULL;
}
static void updateLatency(void);
static void refreshActivity(void) {
    if (!feed) return;
    double seconds=[prefs() doubleForKey:@"seconds"];
    NSInteger words=[prefs() integerForKey:@"words"];
    NSArray *values=@[@(words),@([prefs() integerForKey:@"count"]),@(round(seconds/6.)/10.),
                      @(seconds>0 ? round(60*words/seconds) : 0)];
    for (int i=0;i<4;i++) {
        NSString *value=[NSNumberFormatter localizedStringFromNumber:values[i] numberStyle:NSNumberFormatterDecimalStyle];
        metric[i].stringValue=value;
        metric[i].toolTip=value;
        CGFloat size=24;
        NSFont *font;
        do {
            font=[NSFont monospacedDigitSystemFontOfSize:size weight:NSFontWeightSemibold];
            size--;
        } while (size>=12 && [value sizeWithAttributes:@{NSFontAttributeName:font}].width>metric[i].bounds.size.width-5);
        metric[i].font=font;
        detail[i].stringValue=value;
    }
    updateLatency();
    renderFeed();
}

#include "output_ui.h"
#include "library_ui.h"
#include "meetings_ui.h"
static NSPopUpButton *appPicker, *modePicker;
static NSTextField *modelNote;

static void selectMode(void) {
    NSString *app = appPicker.selectedItem.representedObject;
    fillModes(modePicker,app ? [prefs() dictionaryForKey:@"appModes"][app] : outputChoice(prefs(),nil,nil),app!=nil);
}

static void refreshDictation(void) {
    [appPicker removeAllItems];
    [appPicker addItemWithTitle:@"Default for all apps"];
    NSMutableDictionary *names = [NSMutableDictionary dictionary];
    for (NSString *key in [prefs() dictionaryForKey:@"appModes"]) names[key]=key;
    for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
        if (app.activationPolicy==NSApplicationActivationPolicyRegular && app.bundleIdentifier &&
            app.processIdentifier!=getpid()) names[app.bundleIdentifier]=app.localizedName ?: app.bundleIdentifier;
    }
    for (NSString *key in [names keysSortedByValueUsingSelector:@selector(localizedCaseInsensitiveCompare:)]) {
        NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:names[key] action:nil keyEquivalent:@""];
        item.representedObject = key;
        item.toolTip = key;
        [appPicker.menu addItem:item];
    }
    selectMode();
    modelNote.stringValue = @"Local rule-based cleanup is available for short dictations in Clean mode.";
}

@implementation VoxaController
- (void)testMic:(id)sender { testInput(); }
- (void)saveKeys:(id)sender { applyBindings(); }
- (void)resetKeys:(id)sender { showBindings(defaultsForKeys(),0); applyBindings(); }
- (void)windowWillClose:(NSNotification *)note {
    if (testingMic) finishMeter(@"Test stopped.");
}
- (void)windowDidMiniaturize:(NSNotification *)note {
    if (testingMic) finishMeter(@"Test stopped.");
}
- (void)pickApp:(id)sender { selectMode(); }
- (void)pickMode:(NSPopUpButton *)sender {
    NSString *app = appPicker.selectedItem.representedObject;
    id mode = sender.selectedItem.representedObject;
    if (!app) [prefs() setObject:mode forKey:@"defaultMode"];
    else {
        NSMutableDictionary *modes = [[prefs() dictionaryForKey:@"appModes"] mutableCopy] ?: [NSMutableDictionary dictionary];
        if (!mode) [modes removeObjectForKey:app];
        else modes[app]=mode;
        [prefs() setObject:modes forKey:@"appModes"];
    }
}
- (void)spellings:(id)sender {
    NSAlert *alert = [NSAlert new];
    alert.messageText = @"Learned spellings";
    alert.informativeText = [prefs() stringForKey:@"learned"] ?: @"No spellings learned yet.";
    [alert addButtonWithTitle:@"Done"];
    if ([prefs() stringForKey:@"learned"]) [alert addButtonWithTitle:@"Forget all"];
    [alert beginSheetModalForWindow:dashboard completionHandler:^(NSModalResponse response) {
        if (response==NSAlertSecondButtonReturn) [prefs() removeObjectForKey:@"learned"];
    }];
}
- (void)navigate:(NSButton *)sender { showPage(sender.tag); }
- (void)copyLast:(id)sender { (void)sender; voxa_event(5); }
- (void)copyEntry:(NSButton *)sender {
    NSArray *history=[prefs() arrayForKey:@"history"];
    if ((NSUInteger)sender.tag<history.count)
        sender.title=copy_text([history[sender.tag][@"text"] UTF8String]) ? @"Copied" : @"Retry";
}
- (void)refreshInputs:(id)sender { (void)sender; populateInputs(inputs); updateStatus(); }
- (void)choose:(NSPopUpButton *)sender {
    closeWarmInput();
    [prefs() setObject:sender.selectedItem.representedObject forKey:@"input"];
    updateStatus();
}
- (void)playbackLevel:(NSPopUpButton *)sender {
    [prefs() setInteger:sender.indexOfSelectedItem forKey:@"playbackLevel"];
}
- (void)toggle:(NSButton *)sender {
    [prefs() setBool:sender.state==NSControlStateValueOn forKey:sender.identifier];
    if ([sender.identifier isEqual:@"autoLearn"] && !sender.state) stopLearning();
    if ([sender.identifier isEqual:@"keepWarm"] && !sender.state) closeWarmInput();
    if (sender==historySwitch) renderFeed();
    updateStatus();
}
- (void)enableHistory:(id)sender {
    (void)sender;
    historySwitch.state=NSControlStateValueOn;
    [self toggle:historySwitch];
}
- (void)permission:(NSButton *)sender {
    if (sender==micButton) microphone();
    else if (sender==axButton) ask_paste();
    else show_accessibility_setup();
    updateStatus();
}
- (void)login:(NSButton *)sender {
    if (@available(macOS 13.0,*)) {
        NSError *error=nil;
        SMAppService *service=SMAppService.mainAppService;
        if (sender.state) [service registerAndReturnError:&error];
        else [service unregisterAndReturnError:&error];
        refreshLogin();
        if (error) loginNote.stringValue=error.localizedDescription;
    }
}
- (void)model:(NSButton *)sender {
    if (sender.tag==15 && speech_index()==CustomSpeech) chooseGGUF();
    else changeModel(sender);
}
- (void)textDidChange:(NSNotification *)note {
    ruleNote[note.object==editors[1]].stringValue=@"Unsaved changes";
}
- (void)save:(NSButton *)sender {
    NSInteger i=sender.tag, line=0;
    if (!parseRules(editors[i].string,i==0,&line)) {
        ruleNote[i].stringValue=[NSString stringWithFormat:@"Check line %ld for missing text or a duplicate trigger.",(long)line];
        return;
    }
    [prefs() setObject:editors[i].string forKey:i ? @"snippets" : @"dictionary"];
    ruleNote[i].stringValue=@"Saved on this Mac";
}
- (void)clear:(NSButton *)sender {
    NSAlert *alert=[NSAlert new];
    alert.messageText=sender.tag ? @"Clear saved dictations?" : @"Reset usage statistics?";
    alert.informativeText=sender.tag ? @"This deletes all saved text. The last replay remains in memory." :
        @"This resets all totals. Saved dictations will stay on this Mac.";
    [alert addButtonWithTitle:@"Cancel"];
    [alert addButtonWithTitle:sender.title];
    if ([alert runModal]!=NSAlertSecondButtonReturn) return;
    if (sender.tag) [prefs() removeObjectForKey:@"history"];
    else for (NSString *key in @[@"count",@"words",@"seconds",@"decodeTotal",@"cleanupTotal",@"timedCount"]) [prefs() removeObjectForKey:key];
    refreshActivity();
}
- (void)controlTextDidChange:(NSNotification *)note { (void)note; renderFeed(); }
- (void)windowDidBecomeKey:(NSNotification *)note { (void)note; updateStatus(); }
- (void)windowDidResize:(NSNotification *)note { (void)note; renderFeed(); }
@end

static BOOL matchesHistory(NSDictionary *entry, NSString *query) {
    return !query.length || [entry[@"text"] localizedCaseInsensitiveContainsString:query] ||
        [entry[@"raw"] localizedCaseInsensitiveContainsString:query];
}

static void renderFeed(void) {
    if (!feed) return;
    CGFloat w=feed.contentSize.width;
    NSView *list=[[VoxaPage alloc] initWithFrame:NSMakeRect(0,0,w,1)];
    NSArray *history=[prefs() arrayForKey:@"history"];
    NSString *query=[search.stringValue stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    BOOL enabled=[prefs() boolForKey:@"saveHistory"];
    CGFloat y=0;
    NSCalendar *calendar=NSCalendar.currentCalendar;
    NSDate *previous=nil;
    for (NSUInteger i=0;i<history.count;i++) {
        NSString *text=history[i][@"text"];
        if (!matchesHistory(history[i],query)) continue;
        NSDate *date=history[i][@"date"];
        if (!previous || ![calendar isDate:previous inSameDayAsDate:date]) {
            NSString *day=[calendar isDateInToday:date] ? @"Today" : [calendar isDateInYesterday:date] ?
                @"Yesterday" : [NSDateFormatter localizedStringFromDate:date dateStyle:NSDateFormatterLongStyle timeStyle:NSDateFormatterNoStyle];
            label(list,0,y+8,w,11,day.uppercaseString,Secondary,YES);
            previous=date;
            y+=35;
        }
        NSString *time=[NSDateFormatter localizedStringFromDate:date dateStyle:NSDateFormatterNoStyle timeStyle:NSDateFormatterShortStyle];
        label(list,0,y+16,78,12,time,Secondary,NO);
        NSString *summary=text.length>360 ? [[text substringWithRange:[text rangeOfComposedCharacterSequencesForRange:NSMakeRange(0,360)]] stringByAppendingString:@"…"] : text;
        NSTextField *body=paragraph(list,80,y+14,w-216,summary);
        body.textColor=ink(Primary);
        body.selectable=YES;
        action(list,NSMakeRect(w-136,y+10,76,28),history[i][@"raw"] ? @"Compare" : @"Details",@selector(compareEntry:),i,0,Accent);
        action(list,NSMakeRect(w-62,y+10,62,28),@"Copy",@selector(copyEntry:),i,0,Accent);
        y=NSMaxY(body.frame)+15;
        box(list,NSMakeRect(0,y,w,1),Line,0);
        y+=1;
    }
    if (!y) {
        NSView *empty=box(list,NSMakeRect(0,5,w,204),Surface,16);
        symbol(empty,query.length ? @"magnifyingglass" : @"waveform",w/2-18,26,36,Accent);
        NSString *title=query.length ? @"No matching dictations" : enabled ? @"Your first dictation starts here" : @"Dictation history is off";
        label(empty,0,76,w,17,title,Primary,YES).alignment=NSTextAlignmentCenter;
        NSString *help=query.length ? @"Try searching for a different word." :
            enabled ? @"Use your recording shortcut in a text field." : @"Keep transcripts locally with limits you choose in Settings.";
        label(empty,0,105,w,13,help,Secondary,NO).alignment=NSTextAlignmentCenter;
        if (!enabled && !query.length)
            action(empty,NSMakeRect(w/2-72,139,144,34),@"Turn on history",@selector(enableHistory:),0,Accent,White);
        y=212;
    }
    [list setFrameSize:NSMakeSize(w,MAX(y,feed.contentSize.height))];
    feed.documentView=list;
    [list scrollPoint:NSZeroPoint];
}

static void buildHome(NSView *v) {
    CGFloat w=v.bounds.size.width, h=v.bounds.size.height, left=w-246;
    label(v,0,0,220,27,@"Dictation",Primary,YES);
    NSView *keys=box(v,NSMakeRect(left-215,2,215,32),0,0);
    keys.autoresizingMask=NSViewMinXMargin;
    homeGesture=label(keys,0,6,92,14,@"",Secondary,NO);
    homeGesture.alignment=NSTextAlignmentRight;
    NSView *cap=box(keys,NSMakeRect(100,0,115,31),Surface,8);
    homeKey=label(cap,0,5,115,15,@"",Primary,YES);
    homeKey.alignment=NSTextAlignmentCenter;
    updateHomeKey();
    NSView *hero=[[VoxaPrint alloc] initWithFrame:NSMakeRect(0,62,left,142)];
    hero.autoresizingMask=NSViewWidthSizable;
    [v addSubview:hero];
    label(hero,22,18,250,23,@"Your vocabulary",Cream,YES);
    label(hero,22,54,252,13,@"Add names, phrases and spellings.",White,NO);
    action(hero,NSMakeRect(22,89,148,33),@"Open dictionary  →",@selector(navigate:),Dictionary,Apricot,Primary);

    label(v,0,235,220,18,@"Recent dictations",Primary,YES);
    search=[[NSSearchField alloc] initWithFrame:NSMakeRect(left-179,232,179,28)];
    search.placeholderString=@"Search history";
    search.delegate=controller;
    search.autoresizingMask=NSViewMinXMargin;
    [v addSubview:search];
    feed=[[NSScrollView alloc] initWithFrame:NSMakeRect(0,274,left,h-321)];
    feed.autoresizingMask=NSViewWidthSizable|NSViewHeightSizable;
    feed.drawsBackground=NO;
    feed.hasVerticalScroller=YES;
    feed.scrollerStyle=NSScrollerStyleOverlay;
    [v addSubview:feed];
    copyButton=action(v,NSMakeRect(0,h-34,157,33),@"Copy last dictation",@selector(copyLast:),0,Surface,Primary);
    copyButton.autoresizingMask=NSViewMinYMargin;
    action(v,NSMakeRect(left-164,h-34,164,33),@"History settings  →",@selector(navigate:),Settings,0,Accent).autoresizingMask=NSViewMinXMargin|NSViewMinYMargin;

    NSView *usage=box(v,NSMakeRect(w-222,62,222,248),Sage,17);
    usage.autoresizingMask=NSViewMinXMargin;
    label(usage,19,17,175,16,@"Activity",Primary,YES);
    symbol(usage,@"chart.bar",182,18,18,Accent);
    NSArray *names=@[@"Words",@"Dictations",@"Minutes",@"Words / min"];
    for (int i=0;i<4;i++) {
        CGFloat column=19+(i%2)*99, row=53+(i/2)*72;
        metric[i]=label(usage,column,row,88,24,@"",Forest,YES);
        label(usage,column,row+31,90,12,names[i],Secondary,NO);
    }
    box(usage,NSMakeRect(18,200,186,1),0xd1ddc8,0);
    action(usage,NSMakeRect(9,207,125,33),@"View insights  →",@selector(navigate:),Insights,0,Accent);

    NSView *system=box(v,NSMakeRect(w-222,326,222,204),Surface,17);
    system.autoresizingMask=NSViewMinXMargin;
    label(system,19,16,182,16,@"On this Mac",Primary,YES);
    symbol(system,@"cpu",18,52,17,Accent);
    homeModel=label(system,44,52,172,13,speechName(),Primary,YES);
    symbol(system,@"mic",18,86,17,Accent);
    deviceLabel=label(system,44,86,161,13,@"",Primary,NO);
    symbol(system,@"doc.on.clipboard",18,120,17,Accent);
    accessLabel=label(system,44,120,172,13,@"",Primary,NO);
    action(system,NSMakeRect(12,157,129,32),@"Open settings  →",@selector(navigate:),Settings,0,Accent);
}

static void buildEditor(NSView *v, int i) {
    CGFloat w=v.bounds.size.width, h=v.bounds.size.height;
    paragraph(v,0,60,w,i ? @"Say the trigger by itself to insert a longer passage. Use \\n for line breaks." :
        @"Use one word or replacement per line. Matching ignores case and prioritizes longer phrases.");
    NSView *example=box(v,NSMakeRect(0,110,w,76),Surface,12);
    label(example,16,12,w-32,12,@"EXAMPLE",Secondary,YES);
    label(example,16,36,w-32,14,i ? @"my sign off => Best,\\nAlex" : @"voice app => Voxa",Primary,NO);
    label(v,0,214,w,15,i ? @"Your snippets" : @"Words and replacements",Primary,YES);
    NSScrollView *scroll=[NSTextView scrollableTextView];
    scroll.frame=NSMakeRect(0,245,w,h-309);
    scroll.autoresizingMask=NSViewHeightSizable;
    scroll.wantsLayer=YES;
    scroll.layer.cornerRadius=10;
    scroll.layer.borderColor=ink(0xc8c9bf).CGColor;
    scroll.layer.borderWidth=1;
    NSTextView *view=scroll.documentView;
    view.richText=NO;
    view.allowsUndo=YES;
    view.automaticQuoteSubstitutionEnabled=NO;
    view.automaticDashSubstitutionEnabled=NO;
    view.automaticTextReplacementEnabled=NO;
    view.automaticSpellingCorrectionEnabled=NO;
    view.font=[NSFont systemFontOfSize:15];
    view.textContainerInset=NSMakeSize(10,12);
    view.string=[prefs() stringForKey:i ? @"snippets" : @"dictionary"] ?: @"";
    view.delegate=controller;
    editors[i]=view;
    [v addSubview:scroll];
    ruleNote[i]=label(v,0,h-28,w-170,13,@"",Accent,NO);
    ruleNote[i].autoresizingMask=NSViewMinYMargin;
    action(v,NSMakeRect(w-150,h-39,150,38),@"Save changes",@selector(save:),i,Accent,White).autoresizingMask=NSViewMinYMargin;
}

static void buildGeneral(NSView *v) {
    label(v,0,56,300,17,@"Microphone",Primary,YES);
    inputs=[[NSPopUpButton alloc] initWithFrame:NSMakeRect(-2,85,435,28) pullsDown:NO];
    inputs.target=controller;
    inputs.action=@selector(choose:);
    [v addSubview:inputs];
    action(v,NSMakeRect(445,83,94,29),@"Refresh",@selector(refreshInputs:),0,Surface,Primary);
    label(v,0,133,390,14,@"Microphone access",Primary,NO);
    micButton=action(v,NSMakeRect(445,127,94,30),@"Enable",@selector(permission:),0,Surface,Accent);
    label(v,0,171,390,14,@"Accessibility for automatic paste",Primary,NO);
    axButton=action(v,NSMakeRect(445,165,94,30),@"Enable",@selector(permission:),0,Surface,Accent);
    repair=action(v,NSMakeRect(-4,200,385,28),@"Already on? Show Voxa in Finder and open Accessibility",@selector(permission:),0,0,Accent);
    repair.toolTip=@"Remove the old Voxa entry in Accessibility, then add the selected app.";
    box(v,NSMakeRect(0,240,540,1),Line,0);
    check(v,262,@"Play sounds when recording starts and stops",@"sounds");
    loginButton=check(v,296,@"Launch Voxa at login",@"login");
    loginButton.action=@selector(login:);
    loginNote=label(v,0,324,540,13,@"",Secondary,NO);
    box(v,NSMakeRect(0,357,540,1),Line,0);
    label(v,0,377,540,17,@"Dictation history",Primary,YES);
    historySwitch=check(v,414,@"Save transcripts locally",@"saveHistory");
    NSButton *rawSwitch=check(v,414,@"Include raw speech text",@"saveRaw");
    [rawSwitch setFrameOrigin:NSMakePoint(253,414)];
    limitPicker=outputPicker(v,0,450,230,@selector(policy:));
    historyPolicy(limitPicker,@[@"Last 10 entries",@"Last 50 entries",@"Last 100 entries",@"Last 250 entries"],@[@10,@50,@100,@250],@"historyLimit",50);
    agePicker=outputPicker(v,253,450,257,@selector(policy:));
    historyPolicy(agePicker,@[@"No age limit",@"Last 24 hours",@"Last 7 days",@"Last 30 days",@"Last 90 days"],@[@0,@1,@7,@30,@90],@"historyDays",0);
    label(v,143,502,397,12,@"Turning saving off keeps existing entries until expiry.",Secondary,NO);
    action(v,NSMakeRect(0,495,129,34),@"Clear history",@selector(clear:),1,Surface,Destructive);
}
static void buildDictation(NSView *v) {
    label(v,0,54,540,17,@"Writing mode",Primary,YES);
    appPicker=[[NSPopUpButton alloc] initWithFrame:NSMakeRect(-2,84,318,30) pullsDown:NO];
    modePicker=[[NSPopUpButton alloc] initWithFrame:NSMakeRect(324,84,218,30) pullsDown:NO];
    appPicker.target=modePicker.target=controller;
    appPicker.action=@selector(pickApp:);
    modePicker.action=@selector(pickMode:);
    [v addSubview:appPicker];
    [v addSubview:modePicker];
    paragraph(v,0,126,540,@"Choose a style or saved workflow. Open Output (⌘0) to test modes, create workflows and set website overrides.");
    box(v,NSMakeRect(0,183,540,1),Line,0);
    check(v,204,@"Also refine punctuation with Apple Intelligence",@"localModel");
    modelNote=label(v,0,233,540,13,@"",Secondary,NO);
    box(v,NSMakeRect(0,276,540,1),Line,0);
    label(v,0,296,540,17,@"Voice commands",Primary,YES);
    check(v,330,@"Enable editing and learning in all modes except Literal",@"voiceCommands");
    paragraph(v,0,367,540,@"Select text and say “Voxa, uppercase” or “Voxa, replace Monday with Friday”. Edits need Accessibility and stay out of history.");
    paragraph(v,0,422,540,@"Say “Voxa, learn Sarah as S A R A” to save a spelling on this Mac. Your dictionary takes priority.");
    action(v,NSMakeRect(0,478,195,34),@"Learned spellings…",@selector(spellings:),0,Surface,Accent);
}

static void buildIntelligence(NSView *v) {
    check(v,53,@"Convert spoken punctuation, symbols and formatting",@"spokenFormatting");
    paragraph(v,18,82,518,@"Try “new paragraph”, “open quote”, “question mark” or “user underscore name”. Use Literal mode to dictate the words.");
    check(v,131,@"Match similar-sounding names in my dictionary",@"soundAlike");
    box(v,NSMakeRect(0,172,540,1),Line,0);
    label(v,0,190,540,17,@"Editor context",Primary,YES);
    paragraph(v,0,219,535,@"These options use Accessibility in compatible editors. They stay off until you enable them and are skipped in Literal and Copy only modes.");
    check(v,270,@"Use visible identifiers in Developer mode",@"screenTerms");
    check(v,304,@"Adapt Clean mode to the sentence around the cursor",@"nearbyText");
    check(v,338,@"Learn spelling changes after paste",@"autoLearn");
    paragraph(v,18,369,510,@"For 12 seconds Voxa checks the pasted passage for one corrected word. It saves spelling pairs on this Mac even with history off.");
    action(v,NSMakeRect(0,423,203,34),@"Learned spellings…",@selector(spellings:),0,Surface,Accent);
    action(v,NSMakeRect(213,423,188,34),@"Voice commands  →",@selector(navigate:),Dictation,Surface,Accent);
    paragraph(v,0,476,540,@"Select text and try “Voxa, bullet list”, “Voxa, camel case” or “Voxa, insert urgent before request”.");
}

static void buildSections(void) {
    buildMeetings(pages[MeetingsPage]);
    buildOutput(pages[OutputPage]);
    buildIntelligence(pages[IntelligencePage]);
    buildDictation(pages[Dictation]);
    buildHome(pages[Home]);
    buildEditor(pages[Dictionary],0);
    buildEditor(pages[Snippets],1);
    buildGeneral(pages[Settings]);
    NSView *v=pages[Insights];
    paragraph(v,0,56,540,@"Lifetime totals on this Mac, including dictations you copied manually.");
    NSArray *names=@[@"Total words",@"Completed dictations",@"Minutes recorded",@"Words per minute"];
    for (int i=0;i<4;i++) {
        NSView *card=box(v,NSMakeRect(278*(i%2),112+128*(i/2),262,112),Surface,14);
        label(card,19,16,230,14,names[i],Secondary,NO);
        detail[i]=label(card,19,46,230,32,@"",Primary,YES);
    }
    label(v,0,379,540,16,@"Average processing time after recording",Primary,YES);
    latencyNote=label(v,0,408,540,14,@"",Accent,YES);
    label(v,0,436,540,12,@"Excludes recording, pasting, replays and file imports.",Secondary,NO);
    updateLatency();
    action(v,NSMakeRect(0,465,142,35),@"Reset statistics",@selector(clear:),0,Surface,Destructive);

    buildShortcuts(pages[Shortcuts]);
    buildRecording(pages[RecordingPage]);

    buildLibrary(pages[Models]);
}

static void showPage(Section section) {
    if (section<0 || section>=SectionCount) return;
    if (section!=RecordingPage && testingMic) finishMeter(@"Test stopped.");
    [dashboard makeFirstResponder:nil];
    for (int i=0;i<SectionCount;i++) {
        pages[i].hidden=i!=section;
        ((VoxaButton *)navigation[i]).fill=i==section ? Selected : 0;
        ((VoxaButton *)navigation[i]).foreground=i==section ? Accent : Primary;
        navigation[i].needsDisplay=YES;
    }
    if (section==Settings || section==Home) populateInputs(inputs);
    if (section==Settings) refreshLogin();
    if (section==Dictation) refreshDictation();
    if (section==Home || section==Insights) {pruneHistory();refreshActivity();}
    updateStatus();
}

static void buildDashboard(void) {
    controller=[VoxaController new];
    CGFloat w=MIN(1180,MAX(990,NSScreen.mainScreen.visibleFrame.size.width-60));
    CGFloat h=MIN(758,MAX(650,NSScreen.mainScreen.visibleFrame.size.height-50));
    dashboard=[[NSWindow alloc] initWithContentRect:NSMakeRect(0,0,w,h)
        styleMask:NSWindowStyleMaskTitled|NSWindowStyleMaskClosable|NSWindowStyleMaskMiniaturizable|
                  NSWindowStyleMaskResizable|NSWindowStyleMaskFullSizeContentView
        backing:NSBackingStoreBuffered defer:NO];
    dashboard.title=@"Voxa";
    dashboard.titleVisibility=NSWindowTitleHidden;
    dashboard.titlebarAppearsTransparent=YES;
    dashboard.appearance=[NSAppearance appearanceNamed:NSAppearanceNameAqua];
    dashboard.backgroundColor=ink(Canvas);
    dashboard.releasedWhenClosed=NO;
    dashboard.minSize=NSMakeSize(990,650);
    dashboard.contentView=[[VoxaPage alloc] initWithFrame:NSMakeRect(0,0,w,h)];
    NSView *root=dashboard.contentView;
    root.wantsLayer=YES;
    root.layer.backgroundColor=ink(Canvas).CGColor;
    [dashboard center];
    dashboard.initialFirstResponder=dashboard.contentView;
    [root addSubview:[[VoxaMark alloc] initWithFrame:NSMakeRect(20,58,36,36)]];
    label(root,61,58,128,26,@"Voxa",Forest,YES);
    statusLabel=label(root,w-270,14,246,13,@"",Accent,YES);
    statusLabel.alignment=NSTextAlignmentRight;
    statusLabel.autoresizingMask=NSViewMinXMargin;
    NSView *panelView=box(root,NSMakeRect(198,45,w-208,h-55),White,21);
    panelView.autoresizingMask=NSViewWidthSizable|NSViewHeightSizable;
    panelView.layer.borderWidth=1;
    panelView.layer.borderColor=ink(Line).CGColor;
    NSArray *titles=@[@"Home",@"Insights",@"Dictionary",@"Snippets",@"Shortcuts",@"Models",@"Dictation",@"Recording",@"Intelligence",@"Output",@"Meetings",@"Settings"];
    NSArray *icons=@[@"square.grid.2x2",@"chart.bar",@"book.closed",@"scissors",@"keyboard",@"cpu",@"waveform",@"mic",@"sparkles",@"slider.horizontal.3",@"person.2",@"gearshape"];
    CGFloat offsets[]={99,133,167,201,235,269,303,337,371,405,439,h-62};
    for (int i=0;i<SectionCount;i++) {
        VoxaButton *nav=action(root,NSMakeRect(12,offsets[i],174,34),titles[i],@selector(navigate:),i,0,Primary);
        nav.symbolName=icons[i];
        navigation[i]=nav;
        if (i==Settings) nav.autoresizingMask=NSViewMinYMargin;
        CGFloat width=i==Home ? w-276 : i==Dictionary || i==Snippets ? 610 : 540;
        CGFloat x=i==Home ? 34 : round((w-208-width)/2);
        pages[i]=box(panelView,NSMakeRect(x,36,width,h-119),0,0);
        pages[i].autoresizingMask=NSViewHeightSizable|(i==Home ? NSViewWidthSizable :
            NSViewMinXMargin|NSViewMaxXMargin);
        if (i!=Home) label(pages[i],0,0,width,27,titles[i],Primary,YES);
    }
    NSView *local=box(root,NSMakeRect(16,h-158,166,86),0xebe8db,12);
    local.autoresizingMask=NSViewMinYMargin;
    symbol(local,@"lock",12,13,15,Accent);
    label(local,33,13,130,12,@"On-device only",Accent,YES);
    paragraph(local,11,37,150,@"Audio stays on your Mac and isn’t saved.");
    buildSections();
    dashboard.delegate=controller;
    pruneHistory();
    [NSTimer scheduledTimerWithTimeInterval:60 repeats:YES block:^(__unused NSTimer *timer) {
        if (pruneHistory()) renderFeed();
    }];
    [NSNotificationCenter.defaultCenter addObserverForName:NSCalendarDayChangedNotification
        object:nil queue:NSOperationQueue.mainQueue usingBlock:^(__unused NSNotification *note) {
            renderFeed();
        }];
    refreshModel();
    [NSTimer scheduledTimerWithTimeInterval:1 repeats:YES block:^(__unused NSTimer *timer) {
        meetingsTick();
        if (dashboard.visible) updateStatus();
        NSInteger delay=[prefs() integerForKey:@"unloadAfter"];
        if (delay>0 && resident && !sessionBusy && !importBusy && !meetingBusy && NSProcessInfo.processInfo.systemUptime-lastSpeechUse>=delay)
            voxa_event(20);
    }];
}

static void present(Section section) {
    if (!dashboard) buildDashboard();
    showPage(section);
    [NSApp activateIgnoringOtherApps:YES];
    if (dashboard.miniaturized) [dashboard deminiaturize:nil];
    [dashboard makeKeyAndOrderFront:nil];
}
void open_home(void) { present(Home); }
void open_settings(void) { present(Settings); }
