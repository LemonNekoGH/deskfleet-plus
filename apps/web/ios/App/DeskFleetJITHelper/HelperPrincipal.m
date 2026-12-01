// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Auxiliary app extension principal supporting on-device StikJIT activation.
#import <Foundation/Foundation.h>

@protocol DeskFleetJitHandlerProtocol <NSObject>
+ (void)handleRequestWithContext:(NSExtensionContext *)context
                     pairingPath:(NSString *)pairingPath
                     pairingData:(NSData * _Nullable)pairingData
                       targetPid:(int32_t)targetPid
                     needsScript:(BOOL)needsScript;
@end

@interface DeskFleetHelperPrincipal : NSObject <NSExtensionRequestHandling>
@end

@implementation DeskFleetHelperPrincipal

- (void)beginRequestWithExtensionContext:(NSExtensionContext *)context {
    NSExtensionItem *item = context.inputItems.firstObject;
    NSDictionary *info = item.userInfo;
    NSString *action = [info[@"action"] isKindOfClass:[NSString class]] ? info[@"action"] : nil;

    if ([action isEqualToString:@"enable_jit"]) {
        NSString *pairingPath = [info[@"pairingPath"] isKindOfClass:[NSString class]] ? info[@"pairingPath"] : @"";
        NSData *pairingData = [info[@"pairingData"] isKindOfClass:[NSData class]] ? info[@"pairingData"] : nil;
        int32_t targetPid = [info[@"pid"] intValue];
        BOOL needsScript = [info[@"needsScript"] boolValue];
        Class<DeskFleetJitHandlerProtocol> handlerClass =
            (Class<DeskFleetJitHandlerProtocol>)NSClassFromString(@"DeskFleetJitHelper");
        if (!handlerClass) {
            [self completeContext:context success:NO error:@"DeskFleetJitHelper class unavailable"];
            return;
        }
        [handlerClass handleRequestWithContext:context
                                   pairingPath:pairingPath
                                   pairingData:pairingData
                                     targetPid:targetPid
                                   needsScript:needsScript];
        return;
    }

    [self completeContext:context success:NO error:@"Unsupported DeskFleetJITHelper action"];
}

- (void)completeContext:(NSExtensionContext *)context success:(BOOL)success error:(NSString *)error {
    NSExtensionItem *result = [[NSExtensionItem alloc] init];
    if (error) {
        result.userInfo = @{@"success": @(success), @"error": error};
    } else {
        result.userInfo = @{@"success": @(success)};
    }
    [context completeRequestReturningItems:@[result] completionHandler:nil];
}

@end
