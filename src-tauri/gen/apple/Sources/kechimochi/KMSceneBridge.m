// UIScene life-cycle bridge for Tauri 2 / tao 0.34 on the iOS 27 SDK.
//
// Apps linked against the iOS 27 SDK must adopt the UIScene life cycle or
// UIKit refuses to launch them. tao 0.34 (the version Tauri 2.x uses) still
// creates its `TaoUIWindow` with -initWithFrame: and no scene, and relies on
// the app-level life-cycle callbacks. This bridge:
//   1. declares KMSceneDelegate (wired up in Info.plist via project.yml),
//   2. holds back tao windows created before a scene exists and attaches them
//      to the window scene once it connects, then shows them,
//   3. forwards scene life-cycle events to tao's application delegate, since
//      UIKit stops sending the app-level ones once scenes are adopted.
// Remove this file (and UIApplicationSceneManifest in project.yml) once Tauri
// ships a tao with native scene support (tao >= 0.38).

#import <UIKit/UIKit.h>
#import <objc/message.h>
#import <objc/runtime.h>

static NSHashTable<UIWindow *> *KMPendingWindows(void) {
    static NSHashTable<UIWindow *> *pending;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        pending = [NSHashTable weakObjectsHashTable];
    });
    return pending;
}

static NSHashTable<UIWindow *> *KMWindowsWantingVisibility(void) {
    static NSHashTable<UIWindow *> *wanting;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        wanting = [NSHashTable weakObjectsHashTable];
    });
    return wanting;
}

static BOOL KMIsTaoWindow(UIWindow *window) {
    for (Class cls = object_getClass(window); cls != Nil; cls = class_getSuperclass(cls)) {
        if (strcmp(class_getName(cls), "TaoUIWindow") == 0) {
            return YES;
        }
    }
    return NO;
}

static UIWindowScene *KMConnectedWindowScene(void) {
    for (UIScene *scene in UIApplication.sharedApplication.connectedScenes) {
        if ([scene isKindOfClass:[UIWindowScene class]]) {
            return (UIWindowScene *)scene;
        }
    }
    return nil;
}

static void KMSwizzle(Class cls, SEL original, SEL replacement) {
    Method originalMethod = class_getInstanceMethod(cls, original);
    Method replacementMethod = class_getInstanceMethod(cls, replacement);
    if (class_addMethod(cls, original, method_getImplementation(replacementMethod),
                        method_getTypeEncoding(replacementMethod))) {
        class_replaceMethod(cls, replacement, method_getImplementation(originalMethod),
                            method_getTypeEncoding(originalMethod));
    } else {
        method_exchangeImplementations(originalMethod, replacementMethod);
    }
}

@implementation UIWindow (KMSceneBridge)

+ (void)load {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        KMSwizzle(self, @selector(initWithFrame:), @selector(km_initWithFrame:));
        KMSwizzle(self, @selector(makeKeyAndVisible), @selector(km_makeKeyAndVisible));
    });
}

- (instancetype)km_initWithFrame:(CGRect)frame {
    UIWindow *window = [self km_initWithFrame:frame]; // original implementation
    if (window != nil && window.windowScene == nil && KMIsTaoWindow(window)) {
        UIWindowScene *scene = KMConnectedWindowScene();
        if (scene != nil) {
            window.windowScene = scene;
        } else {
            [KMPendingWindows() addObject:window];
        }
    }
    return window;
}

- (void)km_makeKeyAndVisible {
    if (self.windowScene == nil && KMIsTaoWindow(self)) {
        // No scene yet: show it as soon as the scene connects.
        [KMWindowsWantingVisibility() addObject:self];
        return;
    }
    [self km_makeKeyAndVisible]; // original implementation
}

@end

@interface KMSceneDelegate : UIResponder <UIWindowSceneDelegate>
@property (strong, nonatomic) UIWindow *window;
@end

@implementation KMSceneDelegate

- (void)km_forwardToAppDelegate:(SEL)selector {
    id<UIApplicationDelegate> delegate = UIApplication.sharedApplication.delegate;
    if ([delegate respondsToSelector:selector]) {
        ((void (*)(id, SEL, UIApplication *))objc_msgSend)(delegate, selector, UIApplication.sharedApplication);
    }
}

- (void)scene:(UIScene *)scene
    willConnectToSession:(UISceneSession *)session
                 options:(UISceneConnectionOptions *)connectionOptions {
    if (![scene isKindOfClass:[UIWindowScene class]]) {
        return;
    }
    UIWindowScene *windowScene = (UIWindowScene *)scene;
    NSArray<UIWindow *> *pending = KMPendingWindows().allObjects;
    [KMPendingWindows() removeAllObjects];
    for (UIWindow *window in pending) {
        window.windowScene = windowScene;
        window.frame = windowScene.coordinateSpace.bounds;
        if (self.window == nil) {
            self.window = window;
        }
    }
    NSArray<UIWindow *> *wanting = KMWindowsWantingVisibility().allObjects;
    [KMWindowsWantingVisibility() removeAllObjects];
    for (UIWindow *window in wanting) {
        if (window.windowScene == nil) {
            window.windowScene = windowScene;
        }
        [window makeKeyAndVisible];
    }

    // Deep links delivered at launch arrive here instead of the app delegate.
    id<UIApplicationDelegate> delegate = UIApplication.sharedApplication.delegate;
    for (UIOpenURLContext *context in connectionOptions.URLContexts) {
        if ([delegate respondsToSelector:@selector(application:openURL:options:)]) {
            [delegate application:UIApplication.sharedApplication openURL:context.URL options:@{}];
        }
    }
}

- (void)scene:(UIScene *)scene openURLContexts:(NSSet<UIOpenURLContext *> *)URLContexts {
    id<UIApplicationDelegate> delegate = UIApplication.sharedApplication.delegate;
    for (UIOpenURLContext *context in URLContexts) {
        if ([delegate respondsToSelector:@selector(application:openURL:options:)]) {
            [delegate application:UIApplication.sharedApplication openURL:context.URL options:@{}];
        }
    }
}

- (void)sceneDidBecomeActive:(UIScene *)scene {
    [self km_forwardToAppDelegate:@selector(applicationDidBecomeActive:)];
}

- (void)sceneWillResignActive:(UIScene *)scene {
    [self km_forwardToAppDelegate:@selector(applicationWillResignActive:)];
}

- (void)sceneWillEnterForeground:(UIScene *)scene {
    [self km_forwardToAppDelegate:@selector(applicationWillEnterForeground:)];
}

- (void)sceneDidEnterBackground:(UIScene *)scene {
    [self km_forwardToAppDelegate:@selector(applicationDidEnterBackground:)];
}

@end
